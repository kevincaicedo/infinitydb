//! `INF.IDX`'s programs (DRR M4.5-S10-ddl §1, §7; ADR-0216 D3): one order
//! under the node's DDL ticket. The origin reserves the counters, sends the
//! validate leg to every cell, itself included, asks the writer for the
//! delta and waits for its answer; then every cell applies by the receipt
//! (a peer mints its own from the leg's epoch against the catalog word), or,
//! on a refusal before the swap, every cell returns its reservation by the
//! release leg. `LIST` is a node fold and takes no ticket.

use inf_fabric::IdxLeg;
use inf_store::ddl::{IndexDeclared, IndexRefusal};
use inf_store::{IndexError, IndexId, IndexKeyType, IndexSpec, IndexState, Keyspace, NsId};
use inf_wire::{Domain, Refusal};

use super::ns_ddl::{await_answer, send_idx_leg};
use super::*;

/// The command's own errors (DRR M4.5-S10-ddl §7): one table, which the
/// contract test iterates. A class of ADR-0172 renders from its row.
const ERR_SYNTAX: &str = "ERR syntax error";
const ERR_TYPE: &str = "ERR unknown index type (expected string, i64, f64 or bool)";
const ERR_NAME: &str = "ERR invalid index name";
const ERR_EXISTS: &str = "ERR index name exists";
const ERR_UNKNOWN: &str = "ERR unknown index";
const ERR_NAMESPACE: &str = "ERR unknown namespace";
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
        IndexError::InvalidTransition { .. } => ERR_INTERNAL,
        IndexError::InvalidProgram(_) => ERR_PATH,
        IndexError::TierRefusesIndexes => ERR_TIERED,
        IndexError::Reserve => Refusal::ResourceRefused(Domain::Index).render(),
    }
}

/// The text of the writer's refusal: `NotNext` is unreachable under the
/// ticket and answers as an internal error (DRR M4.5-S10-ddl §2).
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

/// `CREATE <name> ON <ns> PATH <path> TYPE <type>`'s local checks: the name,
/// the namespace, the path through
/// the fence, the type. The registry's own checks run on every cell's
/// validate leg.
fn parse_create(ks: &Keyspace, argv: &[&[u8]]) -> Result<IndexSpec, &'static str> {
    let [_, _, name, on, ns, path, text, ty, word] = argv else { return Err(ERR_SYNTAX) };
    if !keywords_hold([on, path, ty]) {
        return Err(ERR_SYNTAX);
    }
    if !inf_store::valid_index_name(name) {
        return Err(ERR_NAME);
    }
    let key_type = key_type(word).ok_or(ERR_TYPE)?;
    let ns = ks.ns_get(ns).ok_or(ERR_NAMESPACE)?.id;
    let program = compile_path(text)?;
    let (id, generation, state) = (IndexId(0), 0, IndexState::Declared);
    Ok(IndexSpec { id, generation, ns, name: name.to_vec(), program, key_type, state })
}

/// `CREATE`'s three keywords, in their places, ASCII case ignored.
fn keywords_hold(words: [&[u8]; 3]) -> bool {
    let want: [&[u8]; 3] = [b"ON", b"PATH", b"TYPE"];
    words.iter().zip(want).all(|(got, want)| got.eq_ignore_ascii_case(want))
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
        OwnedOutcome::Int(_) | OwnedOutcome::Nil | OwnedOutcome::Bool(_) | OwnedOutcome::Err(_) => {
            LegReply::Refused(error_reply(shared, proto, ERR_INTERNAL))
        }
    }
}

/// `INF.IDX CREATE` (ADR-0216 D3; DRR M4.5-S10-ddl §1's program).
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
    // ADR-0108 D1: one DDL program a node; a second parks, never refused.
    let ticket = loop {
        if let Some(ticket) = control.ddl_try_acquire(shared.cell.0) {
            break ticket;
        }
        shared.ddl_waiters.wait(0).await;
    };
    let reserved = ticket
        .reserve_index_id()
        .and_then(|id| ticket.reserve_index_generation().map(|generation| (id, generation)));
    let (id, generation) = match reserved {
        Ok(pair) => pair,
        Err(refusal) => return error_reply(shared, proto, refusal.render()),
    };
    (spec.id, spec.generation) = (id.id(), generation.generation());
    let pair = inf_store::IndexPair { id: spec.id, generation: spec.generation };
    let declaration = match inf_store::IndexDeclaration::try_new(
        pair,
        spec.ns,
        spec.name.clone(),
        spec.program.clone(),
        spec.key_type,
    ) {
        Ok(declaration) => declaration,
        Err(e) => return error_reply(shared, proto, index_error_text(&e)),
    };
    if let Some(refused) = validate_fan(shared, units, proto, &spec).await {
        release_fan(shared, units, proto).await;
        return refused;
    }
    let requested = control.request_index_create(declaration, id, generation);
    let receipt = match await_answer(shared, &control, requested).await {
        Ok(receipt) => receipt,
        Err(refusal) => {
            release_fan(shared, units, proto).await;
            return error_reply(shared, proto, writer_refusal_text(refusal));
        }
    };
    apply_here(shared, &receipt);
    apply_fan(shared, units, proto, &receipt).await;
    drop(ticket);
    simple_reply(shared, proto, "OK")
}

/// The validate leg on every cell, the origin's first; the first refusal is
/// the reply's. Every cell is asked whatever an earlier one answered, so
/// the release leg finds each in a known state.
async fn validate_fan<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    spec: &IndexSpec,
) -> Option<OwnedReply> {
    let mut first =
        validate_here(shared, spec.clone()).err().map(|text| error_reply(shared, proto, text));
    let leg_of = IdxLeg::ValidateCreate {
        id: spec.id.0,
        generation: spec.generation,
        ns: spec.ns.0,
        key_type: key_type_byte(spec.key_type),
        name: &spec.name,
        program: &spec.program,
    };
    for cell in super::scatter::peer_cells(shared) {
        match leg(shared, units, proto, cell, leg_of).await {
            LegReply::Ok => {}
            LegReply::Refused(reply) | LegReply::Rows(reply) if first.is_none() => {
                first = Some(reply);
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
    release_here(shared);
    for cell in super::scatter::peer_cells(shared) {
        if let LegReply::Refused(reply) | LegReply::Rows(reply) =
            leg(shared, units, proto, cell, IdxLeg::Release).await
        {
            shared.recycle_reply_buf(reply.into_bytes());
        }
    }
}

/// The apply leg on every peer, at the receipt's epoch. It cannot fail: a
/// leg the origin reads as refused stops the node (ADR-0189 D4's shape), and
/// the boot seeds every cell from the catalog (ADR-0216 D8).
async fn apply_fan<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
    receipt: &IndexDeclared,
) {
    let pair = receipt.pair();
    let applied =
        IdxLeg::Apply { id: pair.id.0, generation: pair.generation, epoch: receipt.fan_epoch() };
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

/// This cell's validate leg: its reservation stays in the cell's slot until
/// the apply or the release leg.
fn validate_here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    spec: IndexSpec,
) -> Result<(), &'static str> {
    let reserved =
        shared.store.borrow_mut().idx_create_validate(spec).map_err(|e| index_error_text(&e))?;
    let prior = shared.idx_reserved.replace(Some(reserved));
    debug_assert!(prior.is_none(), "one index DDL program holds the ticket");
    Ok(())
}

fn release_here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(shared: &Shared<O, F>) {
    drop(shared.idx_reserved.take());
}

/// This cell's apply by `receipt`: a reservation missing or a refused
/// apply is a defect under the ticket, and the node stops (ADR-0189 D4).
fn apply_here<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    receipt: &IndexDeclared,
) {
    let applied = match shared.idx_reserved.take() {
        Some(reserved) => shared
            .store
            .borrow_mut()
            .idx_create_apply(reserved, receipt)
            .map_err(|e| format!("{e:?}")),
        None => Err("no reservation".to_owned()),
    };
    if let Err(why) = applied {
        let pair = receipt.pair();
        let detail = format!(
            "cell {} cannot apply the declaration of index {} generation {}: {why}",
            shared.cell.0, pair.id.0, pair.generation
        );
        super::ddl_fail_stop("INF.IDX apply", &detail);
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
            IdxLeg::ValidateCreate { id, generation, ns, key_type, name, program } => {
                let checked = key_type_of(key_type).ok_or(ERR_INTERNAL).and_then(|key_type| {
                    let (name, program) = (name.to_vec(), program.to_vec());
                    let (id, ns, state) = (IndexId(id), NsId(ns), IndexState::Declared);
                    validate_here(
                        shared,
                        IndexSpec { id, generation, ns, name, program, key_type, state },
                    )
                });
                checked.map_err(|text| w.error(text)).is_err()
            }
            IdxLeg::Apply { id, generation, epoch } => {
                let pair = inf_store::IndexPair { id: IndexId(id), generation };
                let word = shared
                    .control
                    .borrow()
                    .as_ref()
                    .map(|c| IndexDeclared::from_leg(pair, epoch, c.catalog_word()));
                match word {
                    Some(Ok(receipt)) => apply_here(shared, &receipt),
                    Some(Err(not)) => {
                        let detail = format!(
                            "cell {} read an apply leg past the word: {not:?}",
                            shared.cell.0
                        );
                        super::ddl_fail_stop("INF.IDX apply leg", &detail);
                    }
                    None => super::ddl_fail_stop("INF.IDX apply leg", "no control plane"),
                }
                false
            }
            IdxLeg::Release => {
                release_here(shared);
                false
            }
            IdxLeg::List => {
                write_rows(&shared.store.borrow(), &mut w);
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

/// `INF.IDX LIST`: a node fold, one element a cell in cell order, each the
/// cell's rows. It holds no ticket.
pub(super) async fn list<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    proto: Protocol,
) -> OwnedReply {
    let mut reply = OpenReply::new(shared.take_reply_buf());
    let mut w = RespWriter::new(reply.reply(), proto);
    w.array_header(usize::from(shared.cells));
    for cell in (0..shared.cells).map(CellId) {
        w.array_header(2);
        w.int(i64::from(cell.0));
        if cell == shared.cell {
            write_rows(&shared.store.borrow(), &mut w);
            continue;
        }
        // Canary `inf_canary_ddl_list_one_cell` (K8): the fold answers from
        // its own cell alone.
        if cfg!(inf_canary_ddl_list_one_cell) {
            w.array_header(0);
            continue;
        }
        match leg(shared, units, proto, cell, IdxLeg::List).await {
            LegReply::Rows(rows) => {
                w.encoded(rows.bytes());
                shared.recycle_reply_buf(rows.into_bytes());
            }
            LegReply::Ok => w.array_header(0),
            LegReply::Refused(refused) => {
                shared.recycle_reply_buf(refused.into_bytes());
                shared.recycle_reply_buf(reply.finish().into_bytes());
                return error_reply(shared, proto, ERR_INTERNAL);
            }
        }
    }
    reply.finish()
}

/// One cell's rows: each index's declaration and this cell's state of it.
/// Arrays of bulk strings and integers, the same bytes in RESP2 and RESP3,
/// so a peer's rows splice into any connection's reply.
fn write_rows(ks: &Keyspace, w: &mut RespWriter<'_>) {
    let registry = ks.idx_registry();
    w.array_header(registry.len());
    for spec in registry.iter() {
        let cell_state = registry.cell_state(spec.id).map_or("-", IndexState::name);
        w.array_header(12);
        w.bulk(b"name");
        w.bulk(&spec.name);
        w.bulk(b"ns");
        w.int(i64::from(spec.ns.0));
        w.bulk(b"id");
        w.int(i64::from(spec.id.0));
        w.bulk(b"generation");
        w.int(i64::try_from(spec.generation).unwrap_or(i64::MAX));
        w.bulk(b"state");
        w.bulk(spec.state.name().as_bytes());
        w.bulk(b"cell_state");
        w.bulk(cell_state.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every registry error and every writer refusal renders a RESP error
    /// line of its own table (DRR M4.5-S10-ddl §7).
    #[test]
    fn every_refusal_renders_an_error_line() {
        let errors = [
            IndexError::Exists,
            IndexError::Unknown,
            IndexError::UnknownNamespace(16),
            IndexError::InvalidName,
            IndexError::TooManyIndexes,
            IndexError::InvalidTransition { from: IndexState::Ready, to: IndexState::Declared },
            IndexError::InvalidProgram("x"),
            IndexError::TierRefusesIndexes,
            IndexError::Reserve,
        ];
        let refusals = [
            IndexRefusal::NotNext,
            IndexRefusal::NamespaceGone,
            IndexRefusal::NamespaceTiered,
            IndexRefusal::NameExists,
            IndexRefusal::TooMany,
            IndexRefusal::UnknownPair,
        ];
        let texts = errors.iter().map(index_error_text).chain(refusals.map(writer_refusal_text));
        for text in texts {
            let class = text.split(' ').next().unwrap_or_default();
            assert!(["ERR", "OOM", "TRYAGAIN"].contains(&class), "{text}");
            assert!(!text.contains('\r') && !text.contains('\n'), "{text}");
        }
        assert_eq!(index_error_text(&IndexError::TooManyIndexes), "ERR index limit reached");
        assert_eq!(index_error_text(&IndexError::Reserve), "OOM index reservation refused");
    }

    #[test]
    fn a_key_type_round_trips_its_leg_byte() {
        for t in [IndexKeyType::Utf8, IndexKeyType::I64, IndexKeyType::F64, IndexKeyType::Bool] {
            assert_eq!(key_type_of(key_type_byte(t)), Some(t));
        }
        assert_eq!(key_type_of(4), None);
        assert_eq!(key_type(b"STRING"), Some(IndexKeyType::Utf8));
        assert_eq!(key_type(b"u64"), None);
    }
}
