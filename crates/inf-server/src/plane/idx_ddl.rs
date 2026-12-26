//! `INF.IDX`'s programs (ADR-0216 D3): one order for `CREATE`, `DROP` and
//! `REBUILD` under the node's DDL ticket. The origin reserves the counters,
//! sends the validate leg to every cell, itself included, asks the writer
//! for the delta and waits for its answer; then every cell applies by the
//! receipt (a peer mints its own from the leg's epoch against the catalog
//! word), or, on a refusal before the swap, every cell returns its
//! reservation by the release leg. `LIST` is a node fold and takes no
//! ticket.

use inf_fabric::IdxLeg;
use inf_store::ddl::{IndexDeclared, IndexRebuilt, IndexRefusal, IndexRetired};
use inf_store::{
    IdxCreateReserved, IdxDropReserved, IdxRebuildReserved, IndexError, IndexId, IndexKeyType,
    IndexPair, IndexRebuild, IndexSpec, IndexState, Keyspace, NsId, RebuildRecheck, RebuildStart,
    RebuildUnapplied,
};
use inf_wire::{Domain, Refusal};

use super::ns_ddl::{await_answer, send_idx_leg};
use super::*;
use crate::control::{ControlHandle, DdlTicket};

/// The command's own errors: one table, which the contract test
/// iterates. A class of ADR-0172 renders from its row.
const ERR_SYNTAX: &str = "ERR syntax error";
const ERR_TYPE: &str = "ERR unknown index type (expected string, i64, f64 or bool)";
const ERR_NAME: &str = "ERR invalid index name";
const ERR_EXISTS: &str = "ERR index name exists";
const ERR_UNKNOWN: &str = "ERR unknown index";
const ERR_NAMESPACE: &str = "ERR unknown namespace";
const ERR_NUMBERED: &str = "ERR indexes on numbered databases are not supported";
const ERR_TIERED: &str = "ERR index on a tiered namespace";
const ERR_PATH: &str = "ERR invalid index path";
const ERR_INTERNAL: &str = "ERR internal: index DDL";
const ERR_NO_CONTROL: &str = "ERR index DDL requires the node control plane";

/// The text of a cell's refusal, by its registry error.
fn index_error_text(e: &IndexError) -> &'static str {
    match e {
        IndexError::Exists => ERR_EXISTS,
        IndexError::Unknown => ERR_UNKNOWN,
        IndexError::UnknownNamespace(_) => ERR_NAMESPACE,
        IndexError::InvalidName => ERR_NAME,
        IndexError::TooManyIndexes => Refusal::LimitReached(Domain::Index).render(),
        IndexError::InvalidTransition { .. } | IndexError::StaleGeneration => ERR_INTERNAL,
        IndexError::InvalidProgram(_) => ERR_PATH,
        IndexError::TierRefusesIndexes => ERR_TIERED,
        IndexError::Reserve => Refusal::ResourceRefused(Domain::Index).render(),
        // The queue drains by itself, a tick at a time.
        IndexError::ReclaimFull => Refusal::CapacityBusy(Domain::Index).render(),
    }
}

/// The text of the writer's refusal: `NotNext` is unreachable under the
/// ticket and answers as an internal error (ADR-0216 D4).
fn writer_refusal_text(refusal: IndexRefusal) -> &'static str {
    match refusal {
        IndexRefusal::NotNext => ERR_INTERNAL,
        IndexRefusal::NamespaceGone => ERR_NAMESPACE,
        IndexRefusal::NamespaceTiered => ERR_TIERED,
        IndexRefusal::NameExists => ERR_EXISTS,
        IndexRefusal::TooMany => Refusal::LimitReached(Domain::Index).render(),
        IndexRefusal::UnknownPair => ERR_UNKNOWN,
    }
}

/// What this cell's validate leg of the program under the ticket holds,
/// until its apply or release leg: one program holds the ticket, so one.
pub(super) enum IdxReserved {
    Create(IdxCreateReserved),
    Drop(IdxDropReserved),
    Rebuild(IdxRebuildReserved),
}

/// The receipt an apply takes, of the verb whose reservation it applies.
#[derive(Copy, Clone)]
enum Receipt<'r> {
    Declared(&'r IndexDeclared),
    Retired(&'r IndexRetired),
    Rebuilt(&'r IndexRebuilt),
}

fn key_type(word: &[u8]) -> Option<IndexKeyType> {
    [
        (&b"string"[..], IndexKeyType::Utf8),
        (b"i64", IndexKeyType::I64),
        (b"f64", IndexKeyType::F64),
        (b"bool", IndexKeyType::Bool),
    ]
    .into_iter()
    .find_map(|(name, t)| word.eq_ignore_ascii_case(name).then_some(t))
}

/// The catalog's byte for a key type, on the validate leg.
fn key_type_byte(t: IndexKeyType) -> u8 {
    match t {
        IndexKeyType::Utf8 => 0,
        IndexKeyType::I64 => 1,
        IndexKeyType::F64 => 2,
        IndexKeyType::Bool => 3,
    }
}

fn key_type_of(byte: u8) -> Option<IndexKeyType> {
    [IndexKeyType::Utf8, IndexKeyType::I64, IndexKeyType::F64, IndexKeyType::Bool]
        .into_iter()
        .find(|t| key_type_byte(*t) == byte)
}

/// `ON <ns>`'s namespace: a named one. A numbered database is refused by
/// its own line: no index is declared on `db0` to `db15` (ADR-0024's
/// `ON <ns>`).
fn namespace_of(ks: &Keyspace, ns: &[u8]) -> Result<NsId, &'static str> {
    if inf_store::is_default_name(ns) {
        return Err(ERR_NUMBERED);
    }
    Ok(ks.ns_get(ns).ok_or(ERR_NAMESPACE)?.id)
}

/// `CREATE <name> ON <ns> PATH <path> TYPE <type>`'s local checks: the name,
/// the type, the namespace, the path through the fence. The registry's own
/// checks run on every cell's validate leg.
fn parse_create(ks: &Keyspace, argv: &[&[u8]]) -> Result<IndexSpec, &'static str> {
    let [_, _, name, on, ns, path, text, ty, word] = argv else { return Err(ERR_SYNTAX) };
    if !keywords_hold([on, path, ty]) {
        return Err(ERR_SYNTAX);
    }
    if !inf_store::valid_index_name(name) {
        return Err(ERR_NAME);
    }
    let key_type = key_type(word).ok_or(ERR_TYPE)?;
    let ns = namespace_of(ks, ns)?;
    let program = compile_path(text)?;
    let (id, generation, state) = (IndexId(0), 0, IndexState::Declared);
    Ok(IndexSpec { id, generation, ns, name: name.to_vec(), program, key_type, state })
}

/// `DROP <name> ON <ns>` and `REBUILD <name> ON <ns>`: the index's name and
/// its namespace. Its pair is read under the ticket.
fn parse_named(ks: &Keyspace, argv: &[&[u8]]) -> Result<(Vec<u8>, NsId), &'static str> {
    let [_, _, name, on, ns] = argv else { return Err(ERR_SYNTAX) };
    if !on.eq_ignore_ascii_case(b"ON") {
        return Err(ERR_SYNTAX);
    }
    if !inf_store::valid_index_name(name) {
        return Err(ERR_NAME);
    }
    Ok((name.to_vec(), namespace_of(ks, ns)?))
}

/// `CREATE`'s three keywords, in their places, ASCII case ignored.
fn keywords_hold(words: [&[u8]; 3]) -> bool {
    let want: [&[u8]; 3] = [b"ON", b"PATH", b"TYPE"];
    words.iter().zip(want).all(|(got, want)| got.eq_ignore_ascii_case(want))
}

/// The pair `name` holds on `ns` now: none for a name absent or retired,
/// as a retry parked behind the first `DROP` sees it (ADR-0216 D2).
fn pair_of(ks: &Keyspace, ns: NsId, name: &[u8]) -> Option<IndexPair> {
    ks.idx_registry()
        .get(ns, name)
        .map(|spec| IndexPair { id: spec.id, generation: spec.generation })
}

#[cfg(feature = "doc")]
fn compile_path(text: &[u8]) -> Result<Vec<u8>, &'static str> {
    let program = inf_doc::path::compile(text).map_err(|_| ERR_PATH)?.as_bytes().to_vec();
    inf_store::validate_index_program(&program).map_err(|_| ERR_PATH)?;
    Ok(program)
}

#[cfg(not(feature = "doc"))]
fn compile_path(_text: &[u8]) -> Result<Vec<u8>, &'static str> {
    Err("ERR indexes require the document engine")
}

/// The writer's form of a parsed `CREATE`, its pair reserved.
#[cfg(feature = "doc")]
fn declaration(spec: &IndexSpec) -> Result<inf_store::IndexDeclaration, IndexError> {
    let pair = IndexPair { id: spec.id, generation: spec.generation };
    let (name, program) = (spec.name.clone(), spec.program.clone());
    inf_store::IndexDeclaration::try_new(pair, spec.ns, name, program, spec.key_type)
}

/// No declaration is built without the document engine; `CREATE`'s parse
/// refuses first ([`compile_path`]).
#[cfg(not(feature = "doc"))]
fn declaration(_spec: &IndexSpec) -> Result<inf_store::IndexDeclaration, IndexError> {
    Err(IndexError::InvalidProgram("indexes require the document engine"))
}

/// One leg's end, read from its reply's variant: `Ok` applied, an error
/// reply the cell's refusal, a success reply the cell's rows.
enum LegReply {
    Ok,
    Refused(OwnedReply),
    Rows(OwnedReply),
}

async fn leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    to: CellId,
    leg: IdxLeg<'_>,
) -> LegReply {
    let waiter = match send_idx_leg(shared, units, to, leg).await {
        Ok(waiter) => waiter,
        Err(refused) => return LegReply::Refused(refused.into_reply(shared, proto)),
    };
    match waiter.await {
        OwnedOutcome::Ok => LegReply::Ok,
        OwnedOutcome::Reply(reply) if reply.is_error() => LegReply::Refused(reply),
        OwnedOutcome::Reply(reply) => LegReply::Rows(reply),
        OwnedOutcome::Int(_)
        | OwnedOutcome::Nil
        | OwnedOutcome::Bool(_)
        | OwnedOutcome::Err(_)
        | OwnedOutcome::Stream { .. } => {
            LegReply::Refused(error_reply(shared, proto, ERR_INTERNAL))
        }
    }
}

/// The node's DDL ticket (ADR-0108 D1): one program a node; a second parks,
/// never refused.
async fn ticket<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    control: &Arc<ControlHandle>,
) -> DdlTicket {
    loop {
        if let Some(ticket) = control.ddl_try_acquire(shared.cell.0) {
            return ticket;
        }
        shared.ddl_waiters.wait(0).await;
    }
}

/// `INF.IDX CREATE` (ADR-0216 D3's program).
pub(super) async fn create<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    argv: &[&[u8]],
) -> OwnedReply {
    let parsed = parse_create(&shared.store.borrow(), argv);
    let mut spec = match parsed {
        Ok(spec) => spec,
        Err(text) => return error_reply(shared, proto, text),
    };
    let Some(control) = shared.control.borrow().clone() else {
        return error_reply(shared, proto, ERR_NO_CONTROL);
    };
    let ticket = ticket(shared, &control).await;
    let reserved = ticket
        .reserve_index_id()
        .and_then(|id| ticket.reserve_index_generation().map(|generation| (id, generation)));
    let (id, generation) = match reserved {
        Ok(pair) => pair,
        Err(refusal) => return error_reply(shared, proto, refusal.render()),
    };
    (spec.id, spec.generation) = (id.id(), generation.generation());
    let pair = IndexPair { id: spec.id, generation: spec.generation };
    let declaration = match declaration(&spec) {
        Ok(declaration) => declaration,
        Err(e) => return error_reply(shared, proto, index_error_text(&e)),
    };
    let leg_of = IdxLeg::ValidateCreate {
        id: spec.id.0,
        generation: spec.generation,
        ns: spec.ns.0,
        key_type: key_type_byte(spec.key_type),
        name: &spec.name,
        program: &spec.program,
    };
    let here = shared.store.borrow_mut().idx_create_validate(spec.clone()).map(IdxReserved::Create);
    if let Some(refused) = validate_fan(shared, units, proto, here, leg_of).await {
        release_fan(shared, units, proto).await;
        return refused.into_reply(shared, proto);
    }
    let requested = control.request_index_create(declaration, id, generation);
    let receipt = match await_answer(shared, &control, requested).await {
        Ok(receipt) => receipt,
        Err(refusal) => {
            release_fan(shared, units, proto).await;
            return error_reply(shared, proto, writer_refusal_text(refusal));
        }
    };
    apply_here(shared, Receipt::Declared(&receipt));
    apply_fan(shared, units, proto, pair, receipt.fan_epoch()).await;
    drop(ticket);
    simple_reply(shared, proto, "OK")
}

/// `INF.IDX DROP` (ADR-0216 D3's program, D9): the record retired, then
/// every cell's tree detached into its reclaim queue. `OK` follows the
/// apply on every cell; the trees' bytes are freed after it, a MAINTAIN
/// slice at a time, and stay attributed to the cell until then.
pub(super) async fn drop_index<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    argv: &[&[u8]],
) -> OwnedReply {
    let parsed = parse_named(&shared.store.borrow(), argv);
    let (name, ns) = match parsed {
        Ok(named) => named,
        Err(text) => return error_reply(shared, proto, text),
    };
    let Some(control) = shared.control.borrow().clone() else {
        return error_reply(shared, proto, ERR_NO_CONTROL);
    };
    let ticket = ticket(shared, &control).await;
    let Some(pair) = pair_of(&shared.store.borrow(), ns, &name) else {
        return error_reply(shared, proto, ERR_UNKNOWN);
    };
    let leg_of = IdxLeg::ValidateDrop { id: pair.id.0, generation: pair.generation };
    let here = shared.store.borrow_mut().idx_drop_validate(pair).map(IdxReserved::Drop);
    if let Some(refused) = validate_fan(shared, units, proto, here, leg_of).await {
        release_fan(shared, units, proto).await;
        return refused.into_reply(shared, proto);
    }
    let requested = control.request_index_retire(&ticket, pair);
    let receipt = match await_answer(shared, &control, requested).await {
        Ok(receipt) => receipt,
        Err(refusal) => {
            release_fan(shared, units, proto).await;
            return error_reply(shared, proto, writer_refusal_text(refusal));
        }
    };
    apply_here(shared, Receipt::Retired(&receipt));
    apply_fan(shared, units, proto, pair, receipt.fan_epoch()).await;
    drop(ticket);
    simple_reply(shared, proto, "OK")
}

/// Who asked a `REBUILD` program (ADR-0216 D6): a client, by name, or this
/// cell's own request, which its MAINTAIN started at a generation.
#[derive(Copy, Clone)]
pub(super) enum RebuildSource<'a> {
    Client { name: &'a [u8], ns: NsId },
    Cell(RebuildStart),
}

/// Whose refusal ended a program before its swap: this cell's validate leg,
/// a peer's (its reply, as the leg carried it), or the writer's.
pub(super) enum RefusedBy {
    Here(IndexError),
    Peer(OwnedReply),
    Writer(IndexRefusal),
}

impl RefusedBy {
    /// The client's reply: a peer's as it came, the others by their tables.
    fn into_reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        self,
        shared: &Shared<O, F>,
        proto: Protocol,
    ) -> OwnedReply {
        match self {
            RefusedBy::Here(e) => error_reply(shared, proto, index_error_text(&e)),
            RefusedBy::Peer(reply) => reply,
            RefusedBy::Writer(refusal) => error_reply(shared, proto, writer_refusal_text(refusal)),
        }
    }
}

/// A `REBUILD` program's end, a type the entry matches: the client's
/// renders it, the cell's writes its request by it (`idx_rebuild_end`).
pub(super) enum RebuildEnd {
    /// The delta applied on every cell: the apply cleared every request.
    Applied,
    /// Refused before the swap; every reservation released.
    Refused(RefusedBy),
    /// The node's generation counter is spent; nothing reserved.
    Spent,
    /// The cell's request moved, under the ticket or at the send; nothing
    /// sent to the writer.
    Overtaken,
}

/// `INF.IDX REBUILD` (ADR-0216 D3's program, D4), the client's entry: its
/// name parsed, the program run, its end rendered.
pub(super) async fn rebuild<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    argv: &[&[u8]],
) -> OwnedReply {
    let parsed = parse_named(&shared.store.borrow(), argv);
    let (name, ns) = match parsed {
        Ok(named) => named,
        Err(text) => return error_reply(shared, proto, text),
    };
    let Some(control) = shared.control.borrow().clone() else {
        return error_reply(shared, proto, ERR_NO_CONTROL);
    };
    let source = RebuildSource::Client { name: &name, ns };
    match rebuild_program(shared, units, proto, &control, source).await {
        RebuildEnd::Applied => simple_reply(shared, proto, "OK"),
        RebuildEnd::Refused(by) => by.into_reply(shared, proto),
        RebuildEnd::Spent => {
            error_reply(shared, proto, Refusal::IdentityExhausted(Domain::Index).render())
        }
        // A client's source has no recheck, so nothing overtakes it.
        RebuildEnd::Overtaken => error_reply(shared, proto, ERR_INTERNAL),
    }
}

/// The `idx-rebuild` task's future (ADR-0233 D2): the cell's own `REBUILD`
/// program for the request step (2) started, with no client and no reply,
/// over the control plane step (2) read. Its end writes the request; a
/// refusal also sets the cell's retry delay, whatever the request reads,
/// since the refused attempt took the ticket. The cell's slot reads held
/// until the future ends, on every path; the task's unit returns then too.
pub(super) async fn cell_rebuild<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: Rc<Shared<O, F>>,
    units: GateUnits,
    (start, control): (RebuildStart, Arc<ControlHandle>),
) {
    let _slot = SlotHeld::hold(&shared.idx_rebuild_held);
    let source = RebuildSource::Cell(start);
    let end = rebuild_program(&shared, &units, Protocol::Resp2, &control, source).await;
    let unapplied = match end {
        RebuildEnd::Applied => {
            // The plant forgets a refused index once its program applies.
            #[cfg(inf_canary_ddl_held_refusal_sets_no_delay)]
            if shared.node.idx_refused_last.get() == Some(start.id) {
                shared.node.idx_refused_last.set(None);
            }
            return;
        }
        RebuildEnd::Refused(by) => {
            if let RefusedBy::Peer(reply) = by {
                shared.recycle_reply_buf(reply.into_bytes());
            }
            let due = shared.now.get().0.saturating_add(retry_delay(&shared).0);
            // The plants: no refusal sets a delay, or only the second refusal
            // in a row of one index sets none (a held index's), so the cell's
            // next program starts at its next tick.
            #[cfg(inf_canary_ddl_held_refusal_sets_no_delay)]
            let again = shared.node.idx_refused_last.replace(Some(start.id)) == Some(start.id);
            #[cfg(not(inf_canary_ddl_held_refusal_sets_no_delay))]
            let again = false;
            if !cfg!(inf_canary_ddl_refused_sets_no_delay) && !again {
                shared.idx_rebuild_due.set(Nanos(due));
            }
            RebuildUnapplied::Refused
        }
        RebuildEnd::Spent => RebuildUnapplied::Spent,
        RebuildEnd::Overtaken => RebuildUnapplied::Overtaken,
    };
    shared.store.borrow_mut().idx_rebuild_end(start, unapplied);
}

/// The cell's one `idx-rebuild` slot read held (ADR-0233 D2): set where the
/// task's future begins, cleared by this guard's drop wherever it ends, so
/// step (2) asks the class for no permit while the slot holds a task.
struct SlotHeld<'a>(&'a Cell<bool>);

impl<'a> SlotHeld<'a> {
    fn hold(held: &'a Cell<bool>) -> SlotHeld<'a> {
        debug_assert!(!held.get(), "one idx-rebuild task a cell");
        held.set(true);
        SlotHeld(held)
    }
}

impl Drop for SlotHeld<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// Sets the delay this cell's next refusal of its own rebuild program
    /// waits (ADR-0216 D6): a test host reads the same rows at the delay's
    /// floor, the control leg of the shipped delay's.
    ///
    /// # Errors
    /// The floor, [`IDX_REBUILD_RETRY_MIN`](crate::limits::IDX_REBUILD_RETRY_MIN),
    /// for a delay below it; nothing is set.
    #[cfg(feature = "test-support")]
    pub fn set_idx_rebuild_retry(&mut self, delay: Nanos) -> Result<(), Nanos> {
        let floor = crate::limits::IDX_REBUILD_RETRY_MIN;
        if delay < floor {
            return Err(floor);
        }
        self.shared.idx_rebuild_retry.set(delay);
        Ok(())
    }

    /// The cell's fsync watermark as its durable plane holds it (every seq
    /// at or below it is durable), `None` without one: a test host's read
    /// for the index word's wait, apart from the copy each MAINTAIN tick
    /// hands the keyspace (ADR-0227 D21 rule 5).
    #[cfg(feature = "test-support")]
    pub fn durable_seq(&self) -> Option<u64> {
        use crate::durable::ack_class::AckClasses;
        self.shared.durable.borrow().as_ref().map(AckClasses::durable_seq)
    }

    /// Plants a defect in this cell's next numbered-db index bracket (see
    /// [`BracketPlant`]): a test host's entry to the refusals a client meets
    /// only through a defect of the plane.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn plant_index_bracket(&mut self, plant: BracketPlant) {
        self.shared.bracket_plant.set(Some(plant));
    }

    /// Whether a planted bracket defect still waits for its write: `false`
    /// once a write took it, the plant's engagement.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn index_bracket_planted(&self) -> bool {
        self.shared.bracket_plant.get().is_some()
    }

    /// Whether this cell holds a validate leg's reservation (ADR-0216 D3):
    /// none once no program holds the ticket.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn idx_reservation_held(&self) -> bool {
        self.shared.idx_reserved.borrow().is_some()
    }

    /// A `CREATE`'s apply on this cell alone, as its fan reaches the cell at
    /// any delay after a peer's: the declaration, its empty tree queued. A
    /// test host's entry: the catalog is not told.
    ///
    /// # Errors
    /// As [`Keyspace::idx_create`](inf_store::Keyspace::idx_create).
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn idx_declare_here(
        &mut self,
        spec: inf_store::IndexSpec,
    ) -> Result<(), inf_store::IndexError> {
        self.shared.store.borrow_mut().idx_create(spec)
    }

    /// The rebuild's apply on this cell alone, as the node-wide rebuild's fan
    /// runs it on each cell (ADR-0216 D2; ADR-0139 A1.1 step 3): the index's
    /// next generation, a fresh tree, and the walk whose end closes a window
    /// a lost bracket opened. A test host's entry: the catalog is not told.
    /// Answers the new generation.
    ///
    /// # Errors
    /// `Unknown` for an undeclared index, `InvalidTransition` unless `Ready`.
    #[cfg(all(feature = "doc", feature = "test-support"))]
    pub fn idx_rebuild(&mut self, id: inf_store::IndexId) -> Result<u64, inf_store::IndexError> {
        let mut store = self.shared.store.borrow_mut();
        let spec = store.idx_registry().get_by_id(id).ok_or(inf_store::IndexError::Unknown)?;
        let generation = spec.generation + 1;
        store.idx_rebuild(id, generation)?;
        Ok(generation)
    }
}

/// The delay a refusal of the cell's own program holds its next one back
/// by: `IDX_REBUILD_RETRY` as shipped, a test host's setting at or above the
/// floor under `test-support`.
#[cfg(feature = "test-support")]
fn retry_delay<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
) -> Nanos {
    shared.idx_rebuild_retry.get()
}

#[cfg(not(feature = "test-support"))]
fn retry_delay<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    _shared: &Shared<O, F>,
) -> Nanos {
    crate::limits::IDX_REBUILD_RETRY
}

/// `REBUILD`'s one program over its source (ADR-0216 D3, D4, D6): a new
/// generation, and every cell's tree truncated in place and queued for its
/// walk. The client's reads its pair under the ticket; the cell's names its
/// request's and rechecks that it still reads `InFlight` at that generation
/// under the ticket and at the send, so one loss runs one rebuild.
async fn rebuild_program<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    control: &Arc<ControlHandle>,
    source: RebuildSource<'_>,
) -> RebuildEnd {
    let ticket = ticket(shared, control).await;
    let pair = match source {
        RebuildSource::Client { name, ns } => match pair_of(&shared.store.borrow(), ns, name) {
            Some(pair) => pair,
            None => return RebuildEnd::Refused(RefusedBy::Here(IndexError::Unknown)),
        },
        RebuildSource::Cell(start) => {
            if !shared.store.borrow().idx_rebuild_recheck(start, RebuildRecheck::Ticket) {
                return RebuildEnd::Overtaken;
            }
            IndexPair { id: start.id, generation: start.generation }
        }
    };
    let Ok(generation) = ticket.reserve_index_generation() else {
        return RebuildEnd::Spent;
    };
    let rebuild = IndexRebuild { id: pair.id, old: pair.generation, new: generation.generation() };
    let leg_of = IdxLeg::ValidateRebuild { id: pair.id.0, old: rebuild.old, new: rebuild.new };
    let here = shared.store.borrow_mut().idx_rebuild_validate(rebuild).map(IdxReserved::Rebuild);
    if let Some(refused) = validate_fan(shared, units, proto, here, leg_of).await {
        release_fan(shared, units, proto).await;
        return RebuildEnd::Refused(refused);
    }
    // A stop mark's park after the ticket drops the request: nothing is sent.
    if let RebuildSource::Cell(start) = source
        && !shared.store.borrow().idx_rebuild_recheck(start, RebuildRecheck::Send)
    {
        release_fan(shared, units, proto).await;
        return RebuildEnd::Overtaken;
    }
    let requested = control.request_index_rebuild(pair, generation);
    let receipt = match await_answer(shared, control, requested).await {
        Ok(receipt) => receipt,
        Err(refusal) => {
            release_fan(shared, units, proto).await;
            return RebuildEnd::Refused(RefusedBy::Writer(refusal));
        }
    };
    apply_here(shared, Receipt::Rebuilt(&receipt));
    let new = IndexPair { id: pair.id, generation: rebuild.new };
    apply_fan(shared, units, proto, new, receipt.fan_epoch()).await;
    drop(ticket);
    RebuildEnd::Applied
}

/// The validate leg on every cell, the origin's (`here`) first; the first
/// refusal is the reply's. Every cell is asked whatever an earlier one
/// answered, so the release leg finds each in a known state.
async fn validate_fan<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    here: Result<IdxReserved, IndexError>,
    leg_of: IdxLeg<'_>,
) -> Option<RefusedBy> {
    let mut first = hold(shared, here).err().map(RefusedBy::Here);
    for cell in super::scatter::peer_cells(shared) {
        match leg(shared, units, proto, cell, leg_of).await {
            LegReply::Ok => {}
            LegReply::Refused(reply) | LegReply::Rows(reply) if first.is_none() => {
                first = Some(RefusedBy::Peer(reply));
            }
            LegReply::Refused(reply) | LegReply::Rows(reply) => {
                shared.recycle_reply_buf(reply.into_bytes());
            }
        }
    }
    first
}

/// The release leg on every cell: each returns what it reserved, or nothing.
async fn release_fan<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
) {
    // The plant: the fan leaves the origin's own reservation (ADR-0216 D3).
    if !cfg!(inf_canary_ddl_release_skips_cell) {
        drop(shared.idx_reserved.take());
    }
    for cell in super::scatter::peer_cells(shared) {
        if let LegReply::Refused(reply) | LegReply::Rows(reply) =
            leg(shared, units, proto, cell, IdxLeg::Release).await
        {
            shared.recycle_reply_buf(reply.into_bytes());
        }
    }
}

/// The apply leg on every peer, of the delta the writer accepted for
/// `pair` at `epoch`. It cannot fail: a leg the origin reads as refused
/// stops the node (ADR-0189 D4's shape), and the boot seeds every cell from
/// the catalog (ADR-0216 D8).
async fn apply_fan<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    pair: IndexPair,
    epoch: u64,
) {
    let applied = IdxLeg::Apply { id: pair.id.0, generation: pair.generation, epoch };
    for cell in super::scatter::peer_cells(shared) {
        if let LegReply::Refused(reply) | LegReply::Rows(reply) =
            leg(shared, units, proto, cell, applied).await
        {
            let detail = format!(
                "cell {} read cell {}'s apply leg of index {} as refused: {}",
                shared.cell.0,
                cell.0,
                pair.id.0,
                String::from_utf8_lossy(reply.bytes()).trim_end()
            );
            super::ddl_fail_stop("INF.IDX apply leg", &detail);
        }
    }
}

/// This cell's validate leg's end: its reservation stays in the cell's slot
/// until the apply or the release leg.
fn hold<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    validated: Result<IdxReserved, IndexError>,
) -> Result<(), IndexError> {
    let reserved = validated?;
    let prior = shared.idx_reserved.replace(Some(reserved));
    debug_assert!(prior.is_none(), "one index DDL program holds the ticket");
    Ok(())
}

/// The reservation's apply by its verb's receipt.
fn apply_store(
    ks: &mut Keyspace,
    reserved: IdxReserved,
    receipt: Receipt<'_>,
) -> Result<(), String> {
    let applied = match (reserved, receipt) {
        (IdxReserved::Create(r), Receipt::Declared(d)) => ks.idx_create_apply(r, d),
        (IdxReserved::Drop(r), Receipt::Retired(d)) => ks.idx_drop_apply(r, d),
        (IdxReserved::Rebuild(r), Receipt::Rebuilt(d)) => ks.idx_rebuild_apply(r, d),
        _ => return Err("a receipt of another verb".to_owned()),
    };
    applied.map_err(|e| format!("{e:?}"))
}

/// This cell's apply by `receipt`: a reservation missing or a refused
/// apply is a defect under the ticket, and the node stops (ADR-0189 D4).
/// A `DROP` or a `REBUILD` takes its generation's word and stop mark off this
/// cell's row (ADR-0227 D21 rule 1); every other word stands, and the next
/// tick's step (4) stores each word and mark that changed (ADR-0216 D7).
fn apply_here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    receipt: Receipt<'_>,
) {
    let applied = match shared.idx_reserved.take() {
        Some(reserved) => apply_store(&mut shared.store.borrow_mut(), reserved, receipt),
        None => Err("no reservation".to_owned()),
    };
    if let Err(why) = applied {
        let detail = format!("cell {} cannot apply an index delta: {why}", shared.cell.0);
        super::ddl_fail_stop("INF.IDX apply", &detail);
    }
    if !matches!(receipt, Receipt::Declared(_))
        && let Some(control) = shared.control.borrow().as_ref()
    {
        let store = shared.store.borrow();
        let ranks = store.idx_slot_ranks();
        let mut live = [0u64; crate::control::INDEX_SLOTS];
        for spec in store.idx_registry().iter() {
            if let Some(slot) = ranks.slot(spec.id) {
                live[slot] = spec.generation;
            }
        }
        control.index_board().retire_stale(shared.cell.0, |slot| live[slot]);
    }
}

/// A peer's apply leg: its receipt, minted from the leg's epoch against
/// the catalog word, for the verb its reservation names; a rebuild's leg
/// carries the new generation, and the reservation the old.
fn apply_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    pair: IndexPair,
    epoch: u64,
) {
    let Some(control) = shared.control.borrow().clone() else {
        super::ddl_fail_stop("INF.IDX apply leg", "no control plane");
    };
    let word = control.catalog_word();
    let reserved = shared.idx_reserved.borrow().as_ref().map(|reserved| match reserved {
        IdxReserved::Create(_) => (true, None),
        IdxReserved::Drop(_) => (false, None),
        IdxReserved::Rebuild(r) => (false, Some(r.rebuild().old)),
    });
    let minted = match reserved {
        None => super::ddl_fail_stop("INF.IDX apply leg", "no reservation"),
        Some((_, Some(old))) => {
            let rebuild = IndexRebuild { id: pair.id, old, new: pair.generation };
            IndexRebuilt::from_leg(rebuild, epoch, word)
                .map(|r| apply_here(shared, Receipt::Rebuilt(&r)))
        }
        Some((true, None)) => IndexDeclared::from_leg(pair, epoch, word)
            .map(|r| apply_here(shared, Receipt::Declared(&r))),
        Some((false, None)) => IndexRetired::from_leg(pair, epoch, word)
            .map(|r| apply_here(shared, Receipt::Retired(&r))),
    };
    if let Err(not) = minted {
        let detail = format!("cell {} read an apply leg past the word: {not:?}", shared.cell.0);
        super::ddl_fail_stop("INF.IDX apply leg", &detail);
    }
}

/// A peer's leg (FABRIC-IN): answered `Ok`, or with its refusal or rows as
/// the reply's bytes.
pub(super) fn handle_leg<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    from: CellId,
    token: FabricToken,
    leg: IdxLeg<'_>,
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
) {
    let start = scratch.len();
    let reply = scratch.open();
    let written = {
        let mut w = RespWriter::new(reply, Protocol::Resp2);
        match leg {
            IdxLeg::ValidateCreate { id, generation, ns, key_type, name, program } => refused(
                &mut w,
                key_type_of(key_type).ok_or(ERR_INTERNAL).and_then(|key_type| {
                    let (name, program) = (name.to_vec(), program.to_vec());
                    let (id, ns, state) = (IndexId(id), NsId(ns), IndexState::Declared);
                    let spec = IndexSpec { id, generation, ns, name, program, key_type, state };
                    let checked = shared.store.borrow_mut().idx_create_validate(spec);
                    leg_text(hold(shared, checked.map(IdxReserved::Create)))
                }),
            ),
            IdxLeg::ValidateDrop { id, generation } => {
                let pair = IndexPair { id: IndexId(id), generation };
                let checked = shared.store.borrow_mut().idx_drop_validate(pair);
                refused(&mut w, leg_text(hold(shared, checked.map(IdxReserved::Drop))))
            }
            IdxLeg::ValidateRebuild { id, old, new } => {
                let rebuild = IndexRebuild { id: IndexId(id), old, new };
                let checked = shared.store.borrow_mut().idx_rebuild_validate(rebuild);
                refused(&mut w, leg_text(hold(shared, checked.map(IdxReserved::Rebuild))))
            }
            IdxLeg::Apply { id, generation, epoch } => {
                apply_leg(shared, IndexPair { id: IndexId(id), generation }, epoch);
                false
            }
            IdxLeg::Release => {
                drop(shared.idx_reserved.take());
                false
            }
            IdxLeg::List => {
                write_cell(shared.cell, &shared.store.borrow(), &mut w);
                true
            }
        }
    };
    if written {
        let outcome = reply.outcome();
        staged.push((from, token, StagedReply::Bytes(start, scratch.len(), outcome)));
    } else {
        reply.clear();
        staged.push((from, token, StagedReply::Ok));
    }
}

/// A peer's validate leg's refusal, as its reply's text.
fn leg_text(held: Result<(), IndexError>) -> Result<(), &'static str> {
    held.map_err(|e| index_error_text(&e))
}

/// A validate leg's end on a peer: its refusal written, or nothing.
fn refused(w: &mut RespWriter<'_>, checked: Result<(), &'static str>) -> bool {
    checked.map_err(|text| w.error(text)).is_err()
}

/// `INF.IDX LIST`: a node fold, one element a cell in cell order, each the
/// cell's own (`write_cell`). It holds no ticket.
pub(super) async fn list<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
) -> OwnedReply {
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    w.array_header(usize::from(shared.cells));
    for cell in (0..shared.cells).map(CellId) {
        if cell == shared.cell {
            write_cell(cell, &shared.store.borrow(), &mut w);
            continue;
        }
        // Canary `inf_canary_ddl_list_one_cell` (K8): the fold answers from
        // its own cell alone, each peer's element a cell's shape holding
        // nothing, so the reader meets the missing rows, not a malformed one.
        if cfg!(inf_canary_ddl_list_one_cell) {
            w.array_header(3);
            w.int(i64::from(cell.0));
            w.array_header(0);
            write_reclaim((0, 0), &mut w);
            continue;
        }
        // A peer's `LIST` leg answers its rows; any other answer is the
        // fold's internal error, never a cell element standing for rows the
        // leg did not carry (a silent partial result).
        let refused = match leg(shared, units, proto, cell, IdxLeg::List).await {
            LegReply::Rows(rows) => {
                w.encoded(rows.bytes());
                shared.recycle_reply_buf(rows.into_bytes());
                continue;
            }
            LegReply::Ok => None,
            LegReply::Refused(refused) => Some(refused),
        };
        if let Some(refused) = refused {
            shared.recycle_reply_buf(refused.into_bytes());
        }
        shared.recycle_reply_buf(reply.finish().into_bytes());
        return error_reply(shared, proto, ERR_INTERNAL);
    }
    reply.finish()
}

/// One cell's element of `LIST`: `[cell, rows, reclaim]`. Each row is an
/// index's declaration and this cell's state, entries and bytes of it;
/// `reclaim` is the cell's retired trees still being freed and the chunks
/// they hold. Arrays of bulk strings and integers, the same bytes in RESP2
/// and RESP3, so a peer's element splices into any connection's reply.
fn write_cell(cell: CellId, ks: &Keyspace, w: &mut RespWriter<'_>) {
    w.array_header(3);
    w.int(i64::from(cell.0));
    let registry = ks.idx_registry();
    w.array_header(registry.len());
    for spec in registry.iter() {
        let cell_state = registry.cell_state(spec.id).map_or("-", IndexState::name);
        let memory = ks.idx_tree_memory(spec.ns, spec.id);
        let (entries, bytes) = memory.map_or((0, 0), |m| (m.entries, m.total_bytes()));
        let facts = CellFacts::read(ks, spec);
        w.array_header(28);
        w.bulk(b"name");
        w.bulk(&spec.name);
        w.bulk(b"ns");
        w.int(i64::from(spec.ns.0));
        w.bulk(b"id");
        w.int(i64::from(spec.id.0));
        w.bulk(b"generation");
        w.int(saturating(spec.generation));
        w.bulk(b"state");
        w.bulk(spec.state.name().as_bytes());
        w.bulk(b"cell_state");
        w.bulk(cell_state.as_bytes());
        w.bulk(b"entries");
        w.int(saturating(entries));
        w.bulk(b"bytes");
        w.int(saturating(bytes));
        facts.write(registry.served(spec.id).unwrap_or(false), w);
    }
    write_reclaim(ks.idx_reclaim_backlog(), w);
}

/// A cell element's reclaim block: the retired trees and chunks its queue
/// holds.
fn write_reclaim((retired, chunks): (u64, u64), w: &mut RespWriter<'_>) {
    w.array_header(4);
    w.bulk(b"entries");
    w.int(saturating(retired));
    w.bulk(b"chunks");
    w.int(saturating(chunks));
}

/// A row's stop-mark cells (ADR-0227 D18, D21): *kept*, what
/// parked the copy and the cell whose mark did, the generation of this
/// cell's own stop mark standing (0 for none), and whether its word waits for
/// the log. A build without documents attaches no tree: none of them.
#[derive(Default)]
struct CellFacts {
    kept: bool,
    parked: &'static str,
    parked_by: Option<CellId>,
    mark: u64,
    waiting_log: bool,
}

impl CellFacts {
    #[cfg(feature = "doc")]
    fn read(ks: &Keyspace, spec: &inf_store::IndexSpec) -> CellFacts {
        use inf_store::{AttachState, ParkedBy, StopCause};
        // `parked` renders the cause `Parked` carries; a copy in any
        // other state, a vetoed one included, is parked by nothing.
        let (parked, parked_by) = match ks.idx_phase(spec.ns, spec.id) {
            Some(AttachState::Parked(ParkedBy::Mark(cell))) => ("stop_mark", Some(cell)),
            Some(AttachState::Parked(ParkedBy::Stop(cause))) => match cause {
                StopCause::OwnMeasure => ("measure", None),
                StopCause::Shortage => ("shortage", None),
                StopCause::Over | StopCause::Sweep | StopCause::Loss | StopCause::Unreconciled => {
                    ("degrade", None)
                }
            },
            Some(
                AttachState::Loaded
                | AttachState::Queued
                | AttachState::Building(_)
                | AttachState::Converged
                | AttachState::Vetoed(_),
            )
            | None => ("-", None),
        };
        CellFacts {
            kept: ks.idx_kept(spec.ns, spec.id).unwrap_or(false),
            parked,
            parked_by,
            mark: ks.idx_stop_mark(spec.ns, spec.id).unwrap_or(0),
            waiting_log: ks.idx_word_waits_log(spec.ns, spec.id),
        }
    }

    #[cfg(not(feature = "doc"))]
    fn read(_ks: &Keyspace, _spec: &inf_store::IndexSpec) -> CellFacts {
        CellFacts { parked: "-", ..CellFacts::default() }
    }

    /// Six pairs: `served` (the bit), `kept`, `parked`, `parked_by` (-1 but
    /// for a mark), `mark`, `waiting_log`.
    fn write(&self, served: bool, w: &mut RespWriter<'_>) {
        w.bulk(b"served");
        w.int(i64::from(served));
        w.bulk(b"kept");
        w.int(i64::from(self.kept));
        w.bulk(b"parked");
        w.bulk(self.parked.as_bytes());
        w.bulk(b"parked_by");
        w.int(self.parked_by.map_or(-1, |cell| i64::from(cell.0)));
        w.bulk(b"mark");
        w.int(saturating(self.mark));
        w.bulk(b"waiting_log");
        w.int(i64::from(self.waiting_log));
    }
}

fn saturating(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}
