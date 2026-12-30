//! FABRIC-IN: draining peer ops into local execution — one-level batch
//! flattening (F-L18-06: a nested batch is dropped whole, never recursed),
//! apply staging with prefetch, and the parse stage for batched argv.

use super::conn::{OpenNext, RunReplies};
use super::*;

/// One drained fabric op, handled while its payload still borrows the ring
/// slot (zero copies in): `Reply` completes the origin-side gate inline;
/// `Apply`/`Read` execute against the store and stage their reply bytes
/// into `scratch` (the fabric itself is borrowed by the drain — replies
/// ship right after it ends). `orphans` counts gate-less replies for the
/// fabric tripwire.
///
/// `Batch` is flattened exactly one level here and the leaf handler never
/// recurses (F-L18-06, INFINITY_STYLE §Control flow): the bound is the
/// plane's own, not only the codec's `CodecError::NestedBatch`.
#[allow(clippy::too_many_arguments)] // the FABRIC-IN drain context, not an API surface
pub(super) fn handle_fabric_op<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    now: Nanos,
    from: CellId,
    op: Op<'_>,
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
    orphans: &mut u64,
) {
    match op {
        Op::Batch { ops } => {
            for leaf in ops {
                handle_fabric_leaf(shared, now, from, leaf, scratch, staged, orphans);
            }
        }
        leaf @ (Op::Read { .. }
        | Op::Write { .. }
        | Op::Apply { .. }
        | Op::ApplyNs { .. }
        | Op::Reply { .. }
        | Op::AdoptConn { .. }
        | Op::StreamStep { .. }
        | Op::StreamResult { .. }
        | Op::IdxLeg { .. }
        | Op::QueryOp { .. }) => {
            handle_fabric_leaf(shared, now, from, leaf, scratch, staged, orphans)
        }
    }
}

/// Drops a batch found inside a batch without recursion: an explicit work
/// list unwinds the tree and every leaf op is counted on
/// `nested_batch_ops_dropped`. Never reached from the wire (the codec
/// refuses the shape); an in-process producer that builds one loses its
/// ops here instead of the plane's stack.
fn drop_nested_batch<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    ops: Vec<Op<'_>>,
) {
    let mut pending = ops;
    let mut dropped = 0u64;
    while let Some(op) = pending.pop() {
        match op {
            Op::Batch { ops } => pending.extend(ops),
            Op::Read { .. }
            | Op::Write { .. }
            | Op::Apply { .. }
            | Op::ApplyNs { .. }
            | Op::Reply { .. }
            | Op::AdoptConn { .. }
            | Op::StreamStep { .. }
            | Op::StreamResult { .. }
            | Op::IdxLeg { .. }
            | Op::QueryOp { .. } => dropped += 1,
        }
    }
    shared.nested_batch_ops_dropped.set(shared.nested_batch_ops_dropped.get() + dropped);
}

/// The non-recursive body of [`handle_fabric_op`]: one leaf op.
#[allow(clippy::too_many_arguments)] // the FABRIC-IN drain context, not an API surface
fn handle_fabric_leaf<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    now: Nanos,
    from: CellId,
    op: Op<'_>,
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
    orphans: &mut u64,
) {
    match op {
        Op::Reply { token, outcome } => {
            // An adopt ack (ADR-0128): the drain returned its credit and
            // settled its pair charge; it completes no gate and records no
            // hop RTT. The pair's waiters wake once the drain ends.
            if shared.retire_adopt_ack(token.0) {
                return;
            }
            let outcome = owned_outcome(shared, outcome);
            // A recorded hop's round trip is taken here, at delivery, from
            // the send time its holder kept: recording at the pump's await
            // would charge head-of-line parking to the fabric.
            if FabricGate::complete(&shared.gate, token.0, outcome, now) == Delivery::Orphan {
                *orphans += 1;
            }
        }
        Op::Apply { token, cmd, args, program, .. } => {
            let mut table = ArgvTable::new();
            let argv = table.lay(args);
            handle_apply(shared, from, token, cmd, program, argv, None, scratch, staged);
        }
        Op::Read { token, key, .. } => {
            let start = scratch.len();
            // M0 vocabulary: the typed Read has no db field; it serves db 0
            // (the M1 paths ship GETs as Apply with the packed db byte). A
            // hit stages the bare value, pasted through the writer's one
            // entry for pre-encoded bytes. The bare value is no frame, so a
            // hit on an empty value stages zero bytes and the origin refuses
            // it as `ErrCode::EmptyReply` (every reply is at least one frame,
            // ADR-0190 D2). No production path sends this op; whichever
            // first does owns giving the found value a frame.
            let reply = scratch.open();
            let hit = match shared.store.borrow_mut().db_mut(0).get(key, now) {
                Some(value) => {
                    RespWriter::new(reply, Protocol::Resp2).encoded(value);
                    true
                }
                None => false,
            };
            let outcome = reply.outcome();
            let reply = if hit {
                StagedReply::Bytes(start, scratch.len(), outcome)
            } else {
                StagedReply::Nil
            };
            staged.push((from, token, reply));
        }
        Op::ApplyNs { token, cmd, ns, args, program, lane, .. } => {
            let mut table = ArgvTable::new();
            let argv = table.lay(args);
            // A scattered `DBSIZE` leg on a memory namespace (the tiered and
            // pressured shapes go to the pump): a typed count.
            if argv.len() == 1
                && argv[0].eq_ignore_ascii_case(b"DBSIZE")
                && !shared.diverts_to_pump((from, lane), NsId(ns))
                && let Some(n) = {
                    let store = shared.store.borrow();
                    let held = || store.ns_store(NsId(ns)).map_or(0, |s| s.len() as i64);
                    store.ns_get_by_id(NsId(ns)).map(|_| held())
                }
            {
                let now = shared.now.get();
                let mut reply = OpenReply::new(Vec::new());
                RespWriter::new(reply.reply(), Protocol::Resp2).int(n);
                shared.observer.execute(
                    &shared.store,
                    crate::plane::RetainedStep::Command,
                    shared.cell,
                    (ExecOrigin::Fabric(from), ExecScope::Ns(NsId(ns))),
                    (&[b"DBSIZE"], reply.bytes()),
                    now,
                );
                staged.push((from, token, StagedReply::Int(n)));
                return;
            }
            let to = (NsId(ns), lane);
            handle_apply_ns(shared, from, token, cmd, to, program, argv, None, scratch, staged);
        }
        // A batch inside a batch: the plane's own bound (F-L18-06).
        Op::Batch { ops } => drop_nested_batch(shared, ops),
        // The M0 plane speaks Apply; a typed Write from a future peer gets
        // a typed refusal rather than silence.
        Op::Write { token, .. } => staged.push((from, token, StagedReply::Refused)),
        // No stream table exists in this build: a progress frame from a peer
        // is a protocol violation, counted and dropped (ADR-0212 D4).
        Op::StreamStep { .. } | Op::StreamResult { .. } => note_stream_unowned(shared),
        // A leg of an index DDL program (ADR-0216 D3).
        Op::IdxLeg { token, leg } => {
            super::idx_ddl::handle_leg(shared, from, token, leg, scratch, staged);
        }
        // A leg of an `INF.QL` page (ADR-0141 D3, D4).
        #[cfg(feature = "query")]
        Op::QueryOp { token, leg } => {
            super::query::query_leg::handle_leg(shared, from, token, leg, scratch, staged);
        }
        // A build without the query surface reads no leg.
        #[cfg(not(feature = "query"))]
        Op::QueryOp { token, .. } => staged.push((from, token, StagedReply::Refused)),
        Op::AdoptConn { token, fd } => {
            // ADR-0128: a peer's accepted socket becomes this cell's once
            // the drain ends (admission needs the loop context); the ack
            // returns the origin's credit.
            match RawFd::try_from(fd) {
                Ok(fd) => {
                    shared.adopted.borrow_mut().push(fd);
                    staged.push((from, token, StagedReply::Ok));
                }
                Err(_) => staged.push((from, token, StagedReply::Refused)),
            }
        }
    }
}

/// The `Op::ApplyNs` body of [`handle_fabric_leaf`], callable per staged entry as
/// [`handle_apply`] is.
#[allow(clippy::too_many_arguments)] // the FABRIC-IN drain context, not an API surface
fn handle_apply_ns<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    from: CellId,
    token: FabricToken,
    cmd: u8,
    (ns, lane): (NsId, LaneNumber),
    program: bool,
    argv: &[&[u8]],
    first: Option<HashedKey<'_>>,
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
) {
    let from_lane = (from, lane);
    // Canary: a staged apply does not ask for the pump again when it runs, so
    // it passes one of its connection that parked since.
    let passes = cfg!(inf_canary_staged_apply_passes_the_pump) && first.is_some();
    // Named-namespace apply (ADR-0015 D1): the namespace
    // travels as an explicit id; the owner resolves class and
    // semantics authoritatively (never trusting the origin).
    // The codec admits it and no origin sends it, as for an `Apply`.
    if argv.is_empty() {
        staged.push((from, token, StagedReply::Refused));
        return;
    }
    let proto = if cmd & 0x0F == 3 { Protocol::Resp3 } else { Protocol::Resp2 };
    let read = NsApplyRead::of(shared, ns, argv);
    // ADR-0115: an internal row on an unmarked frame is unknown —
    // decided here, before the pump can park it.
    if !program && read.meta().is_some_and(|m| m.flags.contains(CmdFlags::INTERNAL)) {
        let start = scratch.len();
        let reply = scratch.open();
        crate::exec::unknown_command_reply(argv, proto, reply);
        let outcome = reply.outcome();
        staged.push((from, token, StagedReply::Bytes(start, scratch.len(), outcome)));
        return;
    }
    // FIFO is the apply-order currency: a tiered apply, or a durable
    // one behind its origin's pump, joins the pump (ADR-0083 D1).
    // Memory namespaces never queue behind durable pressure
    // (namespace isolation). `fabric_in` wakes the pump after
    // this batch.
    if !passes && shared.diverts_to_pump(from_lane, ns) {
        park_ns_apply(shared, from_lane, token, ns, proto, argv, program, staged);
        return;
    }
    let gate = ApplyGate::on_watermark(read);
    let start = scratch.len();
    let reply = scratch.open();
    let (outcome, opened) = under_mark(shared, token, MarkStore::Ns(ns), program, || {
        shared.execute_ns_owned(from, argv, first, read, gate, proto, ns, program, reply)
    });
    #[cfg(not(feature = "doc"))]
    let _ = opened;
    #[cfg(feature = "doc")]
    if let Some((stream, length)) = opened {
        debug_assert!(matches!(outcome, NsApplyOutcome::Reply), "a read is never gated");
        reply.clear();
        staged.push((from, token, StagedReply::Stream(stream, length)));
        return;
    }
    match outcome {
        // An `always` write's verdict waits on the watermark: the
        // `gated` task publishes it.
        NsApplyOutcome::Gated(seq) => {
            let verdict = GatedVerdict::new(shared, token, seq, reply.detach());
            shared.gated.settle(from, verdict);
        }
        NsApplyOutcome::Reply => {
            // The error, or a reply not gated, leaves at once.
            let outcome = reply.outcome();
            staged.push((from, token, StagedReply::Bytes(start, scratch.len(), outcome)));
        }
        // Staging pressure: nothing executed or staged — the
        // apply parks on the pump and paces instead of refusing
        // with `-BUSY` (M4.5-S27, ADR-0083 D1).
        NsApplyOutcome::Park => {
            reply.clear();
            park_ns_apply(shared, from_lane, token, ns, proto, argv, program, staged);
        }
    }
}

/// Parks an apply on its origin's pump (ADR-0177 D6), with its connection's
/// lane number: the origin's pool gives a slot first, then the argv is copied
/// flat, so a full pool, derived
/// never, answers `Refused` before any effect and copies nothing.
#[allow(clippy::too_many_arguments)] // one parked apply's fields, as FABRIC-IN holds them
fn park_ns_apply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    (from, lane): (CellId, LaneNumber),
    token: FabricToken,
    ns: NsId,
    proto: Protocol,
    argv: &[&[u8]],
    program: bool,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
) {
    let parked = shared.ns_applies.borrow_mut().publish_with(from, &shared.node, || {
        let mut buf = shared.take_cmd_buf();
        buf.clear();
        stage_argv_block(&mut buf, argv);
        NsApply { token, args: OwnedCmd::from_staged(buf), ns, proto, program, lane }
    });
    if let Err(ParkedFull) = parked {
        staged.push((from, token, StagedReply::Refused));
    }
}

/// The `Op::Apply` body of [`handle_fabric_op`], callable per staged entry
/// by the fabric-apply prefetch batch (M2.5 Phase H): argv may borrow the
/// ring slot (inline path) or the stage scratch (batched path), which hands
/// over the hash of its first key.
#[allow(clippy::too_many_arguments)] // the FABRIC-IN drain context, not an API surface
fn handle_apply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    from: CellId,
    token: FabricToken,
    cmd: u8,
    program: bool,
    argv: &[&[u8]],
    first: Option<HashedKey<'_>>,
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
) {
    // The codec admits a zero-argument apply (`ApplyArgs::EMPTY`); no origin
    // encodes one, since every apply carries a parsed argv. Refuse it typed
    // rather than index an empty argv (L12 style row, review 2026-08-30).
    if argv.is_empty() {
        staged.push((from, token, StagedReply::Refused));
        return;
    }
    {
        {
            // Internal pub/sub fabric vocabulary (M1-S10) — intercepted
            // ahead of `execute`, so it needs no registry entries and stays
            // invisible to clients (an `INF.PUBFAN` typed by a client is an
            // unknown command). One first-byte gate keys the comparisons;
            // only a program-marked frame reaches them (ADR-0115 D5) — an
            // unmarked one falls through to the registry, where it is
            // unknown.
            if program && argv[0].first().is_some_and(|b| b | 0x20 == b'i') {
                if handle_pubsub_apply(shared, from, token, argv, scratch, staged) {
                    return;
                }
                // Internal namespace-DDL fan: peers apply the
                // origin-assigned spec; invisible to clients (unknown
                // command if typed) — the INF.PUBFAN discipline.
                if handle_ns_apply(shared, from, token, argv, scratch, staged) {
                    return;
                }
            }
            // `cmd` packs `{db:4 | proto:4}` (ADR-0009): the origin
            // connection's SELECTed database rides the existing byte — no
            // codec change; a bare 2/3 from an M0 peer decodes as db 0.
            let proto = if cmd & 0x0F == 3 { Protocol::Resp3 } else { Protocol::Resp2 };
            let db = u16::from(cmd >> 4);
            // Single-key DEL/UNLINK/EXISTS/TOUCH contributions and DBSIZE
            // stay typed for origin-side aggregation; everything else
            // returns the raw RESP reply.
            let counted = argv.len() == 2
                && [&b"DEL"[..], b"UNLINK", b"EXISTS", b"TOUCH"]
                    .iter()
                    .any(|n| argv[0].eq_ignore_ascii_case(n));
            if counted {
                let n = shared.apply_counted(ExecOrigin::Fabric(from), argv[0], argv[1], db);
                staged.push((from, token, StagedReply::Int(n)));
            } else if argv.len() == 1 && argv[0].eq_ignore_ascii_case(b"DBSIZE") {
                let n = shared.apply_dbsize(ExecOrigin::Fabric(from), db);
                staged.push((from, token, StagedReply::Int(n)));
            } else {
                let start = scratch.len();
                let reply = scratch.open();
                let ((), opened) = under_mark(shared, token, MarkStore::Db(db), program, || {
                    shared.execute_owned_into(
                        ExecOrigin::Fabric(from),
                        argv,
                        first,
                        proto,
                        0,
                        db,
                        None,
                        program,
                        reply,
                    );
                });
                #[cfg(feature = "doc")]
                if let Some((stream, length)) = opened {
                    reply.clear();
                    staged.push((from, token, StagedReply::Stream(stream, length)));
                    return;
                }
                #[cfg(not(feature = "doc"))]
                let _ = opened;
                let outcome = reply.outcome();
                staged.push((from, token, StagedReply::Bytes(start, scratch.len(), outcome)));
            }
        }
    }
}

/// One fabric `Apply` staged by the prefetch batch (M2.5 Phase H — the
/// ADR-0005 pipeline shape applied to the owner-side fabric path, where a
/// drained pack provides the natural batch the demoted parse-time pipeline
/// never had): argv flat-copied into the stage scratch, key hash computed
/// (and index probe lines prefetched) at stage time.
pub(super) struct StagedApply {
    from: CellId,
    token: FabricToken,
    cmd: u8,
    program: bool,
    /// [`asks_for_expiry`] of its argv.
    expiry: bool,
    /// Offset of the flat argv block in the stage scratch.
    off: u32,
    /// The hash of `argv[1]` when the op carries one, computed here for the
    /// batch's prefetch and joined to the copied key when the op runs.
    first: Option<KeyHash>,
    to: StagedStore,
}

/// The store a staged apply runs on.
#[derive(Clone, Copy)]
enum StagedStore {
    Db(u16),
    Ns(NsId, LaneNumber),
}

impl StagedStore {
    /// The store in RAM, whose lines the batch asks for: none for a tiered one.
    fn ram(self, keyspace: &inf_store::Keyspace) -> Option<&inf_store::CellStore> {
        match self {
            StagedStore::Db(db) => keyspace.db(usize::from(db)),
            StagedStore::Ns(ns, _) => keyspace.ns_store(ns),
        }
    }
}

/// Flat-encode `argv` into the stage scratch (the `OwnedCmd` layout:
/// `[argc:u32][end_0..end_{argc-1}:u32][bytes]`, ends relative to the block
/// start). Returns the block offset. A parked entry's flat copy is one block
/// at offset 0 of its own buffer.
pub(super) fn stage_argv_block(bytes: &mut Vec<u8>, argv: &[&[u8]]) -> u32 {
    let off = u32::try_from(bytes.len()).expect("stage scratch fits u32");
    let argc = argv.len();
    let head = 4 + 4 * argc;
    bytes.extend_from_slice(&u32::try_from(argc).expect("argc fits u32").to_le_bytes());
    let mut end = head;
    for a in argv {
        end += a.len();
        bytes.extend_from_slice(&u32::try_from(end).expect("block fits u32").to_le_bytes());
    }
    for a in argv {
        bytes.extend_from_slice(a);
    }
    off
}

/// Decode a staged argv block into `out`, returning argc — the inverse of
/// [`stage_argv_block`] (argc ≤ `out.len()` by the stage gates: the parse
/// stage's `PARSE_STAGE_MAX_ARGS`, the fabric stage's
/// [`MAX_INLINE_APPLY_ARGS`]).
fn read_argv_block<'b>(bytes: &'b [u8], off: u32, out: &mut [&'b [u8]]) -> usize {
    let block = &bytes[off as usize..];
    let argc = u32::from_le_bytes(block[..4].try_into().expect("block header")) as usize;
    let mut start = 4 + 4 * argc;
    for (i, slot) in out[..argc].iter_mut().enumerate() {
        let at = 4 + 4 * i;
        let end = u32::from_le_bytes(block[at..at + 4].try_into().expect("ends table")) as usize;
        *slot = &block[start..end];
        start = end;
    }
    argc
}

/// Bounds on what the parse stage accepts (everything has a limit): larger
/// commands act as flush barriers and execute inline — the flat copy of a
/// big SET value would cost more than the misses it hides.
const PARSE_STAGE_MAX_ARGS: usize = 16;
const PARSE_STAGE_MAX_BYTES: usize = 512;

/// Whether the parse loop may stage this fast-path command. Conn-state
/// mutators (HELLO/SELECT/INF.NS), QUIT, and DEBUG are barriers: they
/// mutate `ConnCx`/plane state the inline path handles (close_requested,
/// stall_request), so they keep the inline path and flush the batch first.
/// Unknown commands stay inline (their error reply keeps pipeline order).
pub(super) fn parse_stageable(
    meta: Option<&'static inf_wire::CommandMeta>,
    argv: &ArgvRef<'_>,
) -> bool {
    let Some(meta) = meta else { return false };
    if matches!(
        meta.id,
        CommandId::Hello
            | CommandId::Select
            | CommandId::InfNs
            | CommandId::Quit
            | CommandId::Debug
    ) {
        return false;
    }
    if argv.len() > PARSE_STAGE_MAX_ARGS {
        return false;
    }
    let mut total = 0usize;
    for i in 0..argv.len() {
        total += argv.arg(i).len();
        if total > PARSE_STAGE_MAX_BYTES {
            return false;
        }
    }
    true
}

/// Flat-encode a parsed argv into the stage scratch (the `stage_argv_block`
/// layout over the `Argv` view instead of slices). Returns the block offset.
pub(super) fn stage_argv_block_argv(bytes: &mut Vec<u8>, argv: &ArgvRef<'_>) -> u32 {
    let off = u32::try_from(bytes.len()).expect("stage scratch fits u32");
    let argc = argv.len();
    let head = 4 + 4 * argc;
    bytes.extend_from_slice(&u32::try_from(argc).expect("argc fits u32").to_le_bytes());
    let mut end = head;
    for i in 0..argc {
        end += argv.arg(i).len();
        bytes.extend_from_slice(&u32::try_from(end).expect("block fits u32").to_le_bytes());
    }
    for i in 0..argc {
        bytes.extend_from_slice(argv.arg(i));
    }
    off
}

/// Execute the staged parse batch: one record-line prefetch pass and one
/// document-root pass over the whole batch (§7.3 + ADR-0044 — dependent
/// misses overlap across the batch instead of serializing per command),
/// then execution in parse order through the same
/// `execute` the inline path uses (the `ConnCx` is read live — replies are
/// byte-identical by construction, pinned by the node e2e).
pub(super) fn flush_parse_stage<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    stage: &mut Vec<StagedParse>,
    stage_bytes: &mut Vec<u8>,
    origin: ExecOrigin,
    conn_cx: &mut ConnCx,
    (out, run): (&mut ReplySink<'_>, ReplyRun),
) {
    if stage.is_empty() {
        debug_assert!(run.is_empty(), "run-kept: a run is promised for a staged command alone");
        return;
    }
    {
        let ks = shared.store.borrow();
        if let Some(store) = ks.db(usize::from(conn_cx.db)) {
            for e in stage.iter().filter(|e| e.has_key) {
                ask_found(store, e.hash, e.expiry);
            }
            for e in stage.iter().filter(|e| e.has_key) {
                store.prefetch_doc_root(e.hash);
            }
        }
    }
    // Where the replies go is decided here, once a run, so the loop of a
    // connection that sends holds no branch for one that does not.
    match out.write_run(run) {
        RunReplies::Out(mut blocks) => {
            execute_stage(shared, stage, stage_bytes, origin, conn_cx, &mut blocks);
        }
        RunReplies::Dropped(mut dropped) => {
            execute_stage(shared, stage, stage_bytes, origin, conn_cx, &mut dropped);
        }
    }
    stage_bytes.clear();
}

/// Executes the staged commands in parse order, each reply opened in
/// `replies` as its command executes.
fn execute_stage<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    stage: &mut Vec<StagedParse>,
    stage_bytes: &[u8],
    origin: ExecOrigin,
    conn_cx: &mut ConnCx,
    replies: &mut impl OpenNext,
) {
    let now = shared.now.get();
    let mut argv_buf: [&[u8]; PARSE_STAGE_MAX_ARGS] = [b""; PARSE_STAGE_MAX_ARGS];
    // Staged commands are never conn-state, so what they execute under is one
    // scope, before and after each.
    let scope = ExecScope::of(conn_cx);
    let (db, proto) = (conn_cx.db, conn_cx.proto);
    for e in stage.drain(..) {
        let argc = read_argv_block(stage_bytes, e.off, &mut argv_buf);
        let argv = &argv_buf[..argc];
        // One reply per staged command, opened as it executes, so its start
        // and outcome are its own (ADR-0190 A1.3).
        shared.parse_stage_commands.set(shared.parse_stage_commands.get() + 1);
        let reply = replies.open_next(e.receiver);
        #[cfg(not(inf_canary_entry_skips_bracket))]
        shared.with_index_bracket(db, e.meta, argv, proto, &mut *reply, |reply| {
            execute(argv, &mut shared.store.borrow_mut(), conn_cx, now, reply);
        });
        // Canary: the parse stage writes an indexed database unbracketed.
        #[cfg(inf_canary_entry_skips_bracket)]
        {
            let _ = (db, e.meta, proto);
            execute(argv, &mut shared.store.borrow_mut(), conn_cx, now, reply);
        }
        shared.observer.execute(
            &shared.store,
            crate::plane::RetainedStep::Command,
            shared.cell,
            (origin, scope),
            (argv, reply.bytes()),
            now,
        );
        // QUIT and DEBUG are stage barriers; a staged command can neither
        // request a close nor a stall.
        debug_assert!(!conn_cx.close_requested.get(), "QUIT is a parse-stage barrier");
        let kept = scope == ExecScope::of(conn_cx) && (db, proto) == (conn_cx.db, conn_cx.proto);
        debug_assert!(kept, "stage-scope-moved: a command that changes the connection is staged");
    }
}

/// The FABRIC-IN drain callback with apply-prefetch on: `Apply` ops stage
/// (copy + hash + index-line prefetch) instead of executing inline; any
/// other op flushes the stage first — an order barrier, so execution and
/// reply order per source pair are exactly the inline path's. `Batch` is
/// flattened exactly one level, never recursed (F-L18-06).
#[allow(clippy::too_many_arguments)] // the FABRIC-IN drain context, not an API surface
pub(super) fn stage_or_handle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    now: Nanos,
    from: CellId,
    op: Op<'_>,
    stage: &mut Vec<StagedApply>,
    stage_bytes: &mut Vec<u8>,
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
    orphans: &mut u64,
) {
    match op {
        Op::Batch { ops } => {
            for leaf in ops {
                stage_or_handle_leaf(
                    shared,
                    now,
                    from,
                    leaf,
                    stage,
                    stage_bytes,
                    scratch,
                    staged,
                    orphans,
                );
            }
        }
        leaf @ (Op::Read { .. }
        | Op::Write { .. }
        | Op::Apply { .. }
        | Op::ApplyNs { .. }
        | Op::Reply { .. }
        | Op::AdoptConn { .. }
        | Op::StreamStep { .. }
        | Op::StreamResult { .. }
        | Op::IdxLeg { .. }
        | Op::QueryOp { .. }) => stage_or_handle_leaf(
            shared,
            now,
            from,
            leaf,
            stage,
            stage_bytes,
            scratch,
            staged,
            orphans,
        ),
    }
}

/// The non-recursive body of [`stage_or_handle`]: one leaf op.
#[allow(clippy::too_many_arguments)] // the FABRIC-IN drain context, not an API surface
fn stage_or_handle_leaf<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    now: Nanos,
    from: CellId,
    op: Op<'_>,
    stage: &mut Vec<StagedApply>,
    stage_bytes: &mut Vec<u8>,
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
    orphans: &mut u64,
) {
    match op {
        // The stage's argv width is a table's inline width; a wider apply
        // (ADR-0120 D2, rare by construction) runs inline behind the stage
        // like any other order barrier.
        Op::Apply { token, cmd, args, program, .. } if args.len() <= MAX_INLINE_APPLY_ARGS => {
            let to = StagedStore::Db(u16::from(cmd >> 4));
            stage_apply(shared, (from, token, cmd, program), to, args, stage, stage_bytes);
        }
        Op::ApplyNs { token, cmd, ns, args, program, lane, .. }
            if ns_apply_stages(shared, NsId(ns), args) =>
        {
            let to = StagedStore::Ns(NsId(ns), lane);
            stage_apply(shared, (from, token, cmd, program), to, args, stage, stage_bytes);
        }
        // A batch inside a batch: nothing executes, so no order barrier —
        // dropped whole and counted (F-L18-06).
        Op::Batch { ops } => drop_nested_batch(shared, ops),
        other @ (Op::Read { .. }
        | Op::Write { .. }
        | Op::Apply { .. }
        | Op::ApplyNs { .. }
        | Op::Reply { .. }
        | Op::AdoptConn { .. }
        | Op::StreamStep { .. }
        | Op::StreamResult { .. }
        | Op::IdxLeg { .. }
        | Op::QueryOp { .. }) => {
            // Canary: an op that is not staged runs before those staged.
            if !cfg!(inf_canary_unstaged_op_passes_the_stage) {
                flush_apply_stage(shared, stage, stage_bytes, scratch, staged);
            }
            handle_fabric_leaf(shared, now, from, other, scratch, staged, orphans);
        }
    }
}

/// What a named apply may carry and be staged: the flat copy of a larger one
/// costs more than the misses it hides, as in the parse stage. A `SET` of a
/// 512-byte value carries some 540 bytes.
const NS_STAGE_MAX_BYTES: usize = 1024;

/// Whether a named apply is staged with its drain's others. One of its name
/// alone has no key to ask for, and a tiered namespace's goes to its origin's
/// pump, which copies it again and asks the store for nothing here. What is
/// not staged runs in its turn.
fn ns_apply_stages<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    ns: NsId,
    args: inf_fabric::ApplyArgs<'_>,
) -> bool {
    (2..=MAX_INLINE_APPLY_ARGS).contains(&args.len())
        && args.iter().map(<[u8]>::len).sum::<usize>() <= NS_STAGE_MAX_BYTES
        && !shared.store.borrow().is_tiered(ns)
}

/// Stages one apply: its argv copied flat, its first key hashed, the lines of
/// that key's index probe asked for, which have the rest of the drain to arrive.
fn stage_apply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    (from, token, cmd, program): (CellId, FabricToken, u8, bool),
    to: StagedStore,
    args: inf_fabric::ApplyArgs<'_>,
    stage: &mut Vec<StagedApply>,
    stage_bytes: &mut Vec<u8>,
) {
    let mut table = ArgvTable::new();
    let argv = table.lay(args);
    let first = argv.get(1).map(|key| shared.hasher.hashed(key).hash());
    let expiry = asks_for_expiry(argv.len());
    if let Some(hash) = first
        && let Some(store) = to.ram(&shared.store.borrow())
    {
        ask_probe(store, hash.get(), expiry);
    }
    let off = stage_argv_block(stage_bytes, argv);
    stage.push(StagedApply { from, token, cmd, program, expiry, off, first, to });
}

/// FABRIC-IN's end (ADR-0212 D7): each pair whose charges settled in the
/// drain wakes the one waiter it names, and the cell's request-bytes gauges
/// read the pair accounts' sum.
pub(super) fn wake_pairs<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
) {
    let mut fabric = shared.fabric.borrow_mut();
    fabric.wakes(|peer, wake| shared.pair_lists.wake(peer, Some(wake)));
    let (request_bytes, request_bytes_max) = fabric.request_bytes();
    shared.node.fabric_request_bytes.set(request_bytes);
    shared.node.fabric_request_bytes_max.set(request_bytes_max);
}

/// Execute the staged applies: one record-line pass and one document-root
/// pass over the whole batch (§7.3 + ADR-0044 — dependent misses overlap
/// across the batch instead of serializing per op), then execution in
/// arrival order.
pub(super) fn flush_apply_stage<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    stage: &mut Vec<StagedApply>,
    stage_bytes: &mut Vec<u8>,
    scratch: &mut ReplyStream,
    staged: &mut Vec<(CellId, FabricToken, StagedReply)>,
) {
    if stage.is_empty() {
        return;
    }
    {
        let ks = shared.store.borrow();
        let keyed = || stage.iter().filter_map(|e| Some((e.first?.get(), e.to, e.expiry)));
        for (hash, to, expiry) in keyed() {
            if let Some(store) = to.ram(&ks) {
                ask_found(store, hash, expiry);
            }
        }
        for (hash, to, _) in keyed() {
            if let Some(store) = to.ram(&ks) {
                store.prefetch_doc_root(hash);
            }
        }
    }
    let mut argv_buf: [&[u8]; MAX_INLINE_APPLY_ARGS] = [b""; MAX_INLINE_APPLY_ARGS];
    #[cfg(any(test, feature = "test-support"))]
    {
        let named = stage.iter().filter(|e| matches!(e.to, StagedStore::Ns(..))).count();
        shared.named_batches.set(shared.named_batches.get() + u64::from(named > 1));
    }
    // Canary: an op is given the hash of the op staged before it.
    let mut before: Option<KeyHash> = None;
    for (at, e) in stage.iter().enumerate() {
        let argc = read_argv_block(stage_bytes, e.off, &mut argv_buf);
        let argv = &argv_buf[..argc];
        let first = e.first.map(|own| {
            let hash = match before.replace(own) {
                Some(neighbour) if cfg!(inf_canary_staged_hash_of_neighbour) => neighbour,
                Some(_) | None => own,
            };
            shared.hasher.rejoin(argv[1], hash)
        });
        let (from, token, cmd, program) = (e.from, e.token, e.cmd, e.program);
        match e.to {
            StagedStore::Db(_) => {
                handle_apply(shared, from, token, cmd, program, argv, first, scratch, staged);
            }
            // Canary: a batch's second named apply is neither run nor answered.
            StagedStore::Ns(..) if at == 1 && cfg!(inf_canary_staged_ns_apply_lost) => {}
            StagedStore::Ns(ns, lane) => {
                let to = (ns, lane);
                handle_apply_ns(
                    shared, from, token, cmd, to, program, argv, first, scratch, staged,
                );
            }
        }
    }
    stage.clear();
    stage_bytes.clear();
}

/// The wire form of a staged reply (ADR-0190 D3): the tag is set from the
/// reply's outcome, never from its bytes. Canary
/// `inf_canary_fabric_error_as_bytes` sends an `Error` reply as `Bytes`.
pub(super) fn wire_reply(bytes: &[u8], outcome: ReplyOutcome) -> Outcome<'_> {
    match outcome {
        ReplyOutcome::Success => Outcome::Bytes(bytes),
        ReplyOutcome::Error if cfg!(inf_canary_fabric_error_as_bytes) => Outcome::Bytes(bytes),
        ReplyOutcome::Error => Outcome::ErrorReply(bytes),
    }
}

/// The outcome one staged reply ships as, its bytes in `scratch`.
pub(super) fn staged_outcome<'a>(scratch: &'a [u8], reply: &StagedReply) -> Outcome<'a> {
    match *reply {
        StagedReply::Bytes(start, end, outcome) => wire_reply(&scratch[start..end], outcome),
        StagedReply::Int(n) => Outcome::Int(n),
        StagedReply::Nil => Outcome::Nil,
        StagedReply::Ok => Outcome::Ok,
        StagedReply::Refused => Outcome::Err(ErrCode::Unknown(0)),
        #[cfg(feature = "doc")]
        StagedReply::Stream(stream, length) => {
            Outcome::StreamReady { stream, length: inf_fabric::StreamLength::Measured(length) }
        }
    }
}

/// The origin's owned copy of a leg's outcome. A reply owns its parked
/// bytes via the reply pool — no per-reply heap traffic on the steady-state
/// path — and its outcome from the wire's variant (ADR-0190 D3).
pub(super) fn owned_outcome<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    outcome: Outcome<'_>,
) -> OwnedOutcome {
    match outcome {
        Outcome::Bytes(bytes) => received_reply(shared, bytes, ReplyOutcome::Success),
        Outcome::ErrorReply(bytes) => received_reply(shared, bytes, ReplyOutcome::Error),
        Outcome::Ok => OwnedOutcome::Ok,
        Outcome::Int(n) => OwnedOutcome::Int(n),
        Outcome::Nil => OwnedOutcome::Nil,
        Outcome::Bool(b) => OwnedOutcome::Bool(b),
        Outcome::Err(code) => OwnedOutcome::Err(code),
        // A stream opens at its entry before its outcome is owned (ADR-0229
        // D5): one here answers an op sent with none, or is unmeasured,
        // which no `JSON.*` producer's is (D4). Refused.
        Outcome::StreamReady { .. } => {
            note_stream_unowned(shared);
            OwnedOutcome::Err(ErrCode::Unknown(0))
        }
    }
}

/// Counts a stream's frame that reached a cell with no place for it: a
/// progress-lane op with no stream table, or a `StreamReady` with no entry.
pub(super) fn note_stream_unowned<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
) {
    shared.stream_ops_unowned.set(shared.stream_ops_unowned.get().saturating_add(1));
}

/// The origin's copy of a leg's reply, its outcome from the wire's variant
/// (ADR-0190 D3). A zero-byte reply is refused here, once, and the gate
/// completes with the fabric refusal; the codec decodes it, so a decode
/// error never strands the gate.
fn received_reply<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    bytes: &[u8],
    outcome: ReplyOutcome,
) -> OwnedOutcome {
    let mut buf = shared.take_reply_buf();
    buf.extend_from_slice(bytes);
    // reply-outcome-allow: the one decode site, the outcome read from the wire's variant
    match OwnedReply::received(buf, outcome) {
        Ok(reply) => OwnedOutcome::Reply(reply),
        Err(ZeroByteReply(buf)) => {
            shared.recycle_reply_buf(buf);
            OwnedOutcome::Err(ErrCode::EmptyReply)
        }
    }
}

#[cfg(test)]
mod apply_stage_tests {
    use std::rc::Rc;

    use inf_fabric::{ApplyArgs, FabricToken, Mesh, MeshConfig, Op};
    use inf_foundation::KeySlot;
    use inf_store::{KeyspaceSeed, StoreConfig};

    use super::{
        CellId, EXPIRY_ASKS, Nanos, NodeInfo, NoopObserver, ReplyStream, ServerPlane, StagedReply,
        flush_apply_stage, handle_fabric_op, stage_or_handle, staged_outcome,
    };
    use crate::plane::wire_rig::{Rig, frame};

    fn plane() -> ServerPlane<NoopObserver, crate::StdSegmentFs> {
        let fabric = Mesh::new(2, MeshConfig::default()).remove(0);
        let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let seed = KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() };
        let built = ServerPlane::new(
            CellId(0),
            2,
            -1,
            seed,
            fabric,
            Rc::new(node),
            admission,
            NoopObserver,
            false,
        );
        built.expect("the server's timer owners fit their cap").0
    }

    /// Each command as the frame an origin sends, `{db:4 | proto:4}` first.
    fn frames(commands: &[(u8, Vec<&[u8]>)]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for (seq, (cmd, argv)) in (1..).zip(commands) {
            let key = argv.get(1).copied().unwrap_or(b"");
            let mut frame = Vec::new();
            inf_fabric::encode(
                &Op::Apply {
                    token: FabricToken::new(CellId(1), seq),
                    slot: KeySlot::of_key(key),
                    cmd: *cmd,
                    program: false,
                    args: ApplyArgs::new(argv).expect("an argv within the cap"),
                },
                &mut frame,
            );
            frames.push(frame);
        }
        frames
    }

    /// The answers `plane` stages to one drain of `frames`, its applies run as
    /// one batch or each from its frame.
    fn replies(
        plane: &ServerPlane<NoopObserver, crate::StdSegmentFs>,
        stages: bool,
        frames: &[Vec<u8>],
    ) -> Vec<(FabricToken, String)> {
        let (shared, now) = (&plane.shared, plane.shared.now.get());
        let (mut stage, mut bytes) = (Vec::new(), Vec::new());
        let (mut scratch, mut staged) = (ReplyStream::new(Vec::new()), Vec::new());
        let mut orphans = 0;
        for frame in frames {
            let op = inf_fabric::decode(frame).expect("a frame of ours");
            if stages {
                stage_or_handle(
                    shared,
                    now,
                    CellId(1),
                    op,
                    &mut stage,
                    &mut bytes,
                    &mut scratch,
                    &mut staged,
                    &mut orphans,
                );
            } else {
                handle_fabric_op(
                    shared,
                    now,
                    CellId(1),
                    op,
                    &mut scratch,
                    &mut staged,
                    &mut orphans,
                );
            }
        }
        let ran = staged.len();
        flush_apply_stage(shared, &mut stage, &mut bytes, &mut scratch, &mut staged);
        assert_eq!(staged.len() > ran, stages, "VACUOUS: which arm stages");
        let answer = |(_, token, reply): &(CellId, FabricToken, StagedReply)| {
            (*token, format!("{:?}", staged_outcome(scratch.as_bytes(), reply)))
        };
        staged.iter().map(answer).collect()
    }

    /// Both stages ask the expiry schedule twice for a write that names a value
    /// and a deadline, and never for a `GET`, a `SET` of a value alone or a
    /// command of no key: each of a batch's two.
    #[test]
    fn a_batch_asks_the_expiry_schedule_for_its_writes_alone() {
        let write: Vec<&[u8]> = vec![b"SET", b"k", b"v", b"PX", b"5000"];
        let asks = || EXPIRY_ASKS.with(|asks| asks.replace((0, 0)));
        let plain: [Vec<&[u8]>; 3] = [vec![b"SET", b"k", b"v"], vec![b"GET", b"k"], vec![b"PING"]];
        let commands = [write, vec![b"SETEX", b"k", b"5", b"v"]].map(|argv| (argv, 2));
        for (argv, asked) in commands.into_iter().chain(plain.map(|argv| (argv, 0))) {
            asks();
            let batch = frames(&[(0x02, argv.clone()), (0x02, argv.clone())]);
            assert_eq!(replies(&plane(), true, &batch).len(), 2);
            assert_eq!(asks(), (asked, asked), "an origin's {:?}", argv[0]);
            let mut rig = Rig::new(1);
            rig.cells[0].plane.shared.parse_prefetch.set(true);
            rig.accept(0, 9);
            rig.rounds(2);
            let staged = rig.cells[0].plane.parse_stage_commands();
            asks();
            rig.send(0, 9, &frame(&argv).repeat(2));
            rig.rounds(4);
            assert_eq!(rig.cells[0].plane.parse_stage_commands() - staged, 2, "{:?}", argv[0]);
            assert_eq!(asks(), (asked, asked), "a client's {:?}", argv[0]);
        }
    }

    /// A batch answers as its commands do one by one, in order: each `GET` and
    /// `SET` finds its own key by the hash the batch kept beside it, an argv
    /// past the stage's width runs in its place between two others, and a
    /// command of no key and one of the next database stand among them.
    #[test]
    fn a_staged_batch_answers_as_its_commands_do_one_by_one() {
        let mut wide: Vec<&[u8]> = vec![b"MSET"];
        for pair in [b"w1", b"w2", b"w3", b"w4", b"w5", b"w6", b"w7", b"w8"] {
            wide.extend([&pair[..], &pair[1..]]);
        }
        assert_eq!(wide.len(), inf_fabric::MAX_INLINE_APPLY_ARGS + 1);
        let commands: Vec<(u8, Vec<&[u8]>)> = vec![
            (0x02, vec![b"SET", b"a", b"1"]),
            (0x02, vec![b"GET", b"b"]),
            (0x02, vec![b"SET", b"b", b"2"]),
            (0x12, vec![b"SET", b"a", b"of the next database"]),
            (0x02, vec![b"GET", b"a"]),
            (0x02, vec![b"DBSIZE"]),
            (0x02, vec![b"GET", b"b"]),
            (0x02, wide),
            (0x02, vec![b"GET", b"w7"]),
            (0x02, vec![b"DEL", b"a"]),
            (0x02, vec![b"GET", b"a"]),
            (0x02, vec![b"SET", b"b", b"3", b"XX", b"GET"]),
            (0x12, vec![b"GET", b"a"]),
            (0x02, vec![b"SET", b"b", b"4", b"NX"]),
            (0x02, vec![b"GET", b"b"]),
        ];
        let frames = frames(&commands);
        let answers = [true, false].map(|stages| replies(&plane(), stages, &frames));
        assert_eq!(answers[0].len(), commands.len());
        assert_eq!(answers[0], answers[1], "a batch answers otherwise than its commands");
        let first = format!("{:?}", inf_fabric::Outcome::Bytes(b"$1\r\n1\r\n"));
        assert_eq!(answers[0][4].1, first, "GET a");
    }

    /// An op of no argument, which the codec admits, is refused by its owner in
    /// either scope, and the batch it stands in goes on.
    #[test]
    fn an_apply_of_no_argument_is_refused_in_both_scopes() {
        let plane = plane();
        let (token, slot, cmd) = (FabricToken::new(CellId(1), 9), KeySlot::of_key(b""), 0x02);
        let (args, ns) = (ApplyArgs::EMPTY, inf_store::FIRST_NAMED_NS_ID);
        for (stages, program) in [(false, false), (false, true), (true, false), (true, true)] {
            let lane = inf_fabric::LaneNumber::default();
            let empty = [
                Op::Apply { token, slot, cmd, args, program },
                Op::ApplyNs { token, slot, cmd, ns, args, program, lane },
            ];
            let mut batch = frames(&[(cmd, vec![b"SET", b"k", b"v"])]);
            batch.extend(empty.map(|op| {
                let mut frame = Vec::new();
                inf_fabric::encode(&op, &mut frame);
                frame
            }));
            batch.extend(frames(&[(cmd, vec![b"GET", b"k"])]));
            let answers = replies(&plane, stages, &batch);
            let refused = format!("{:?}", inf_fabric::Outcome::Err(super::ErrCode::Unknown(0)));
            assert_eq!([&answers[1].1, &answers[2].1], [&refused, &refused], "stages {stages}");
            let found = format!("{:?}", inf_fabric::Outcome::Bytes(b"$1\r\nv\r\n"));
            assert_eq!(answers[3].1, found, "stages {stages}, program {program}");
        }
    }

    /// One command of a random batch, over few keys, so that a batch writes,
    /// ends and reads one key many times: every form of `SET`, the commands
    /// that hash their own key, a key named twice in one `MSET`, and a delete
    /// or an expiry between two of them.
    fn random_command(roll: &mut impl FnMut(u64) -> usize) -> (u8, Vec<Vec<u8>>) {
        const FORMS: [&str; 27] = [
            "GET K",
            "GET K",
            "GET K",
            "SET K V",
            "SET K V",
            "SET K V PX 3",
            "SET K V EXAT 1",
            "SET K V NX",
            "SET K V XX GET",
            "SET K V KEEPTTL",
            "SET K V BADOPTION",
            "DEL K",
            "UNLINK K",
            "EXISTS K",
            "PEXPIRE K 2",
            "PERSIST K",
            "INCR K",
            "APPEND K V",
            "GETDEL K",
            "RENAME K K",
            "COPY K K REPLACE",
            "MSET K V K V",
            "MSET K V K V K V K V K V K V K V K V",
            "GET",
            "GET K K",
            "DBSIZE",
            "FLUSHDB",
        ];
        let keys = [&b"a"[..], b"b", b"ab", b"", b"a-key-of-more-than-sixteen-bytes"];
        let db = u8::from(roll(4) == 0);
        let words = FORMS[roll(FORMS.len() as u64)].split(' ').map(|word| match word {
            "K" => keys[roll(keys.len() as u64)].to_vec(),
            "V" => vec![b'0' + roll(10) as u8; roll(3) * 40],
            word => word.as_bytes().to_vec(),
        });
        (db << 4 | 2, words.collect())
    }

    /// Batches of random commands, the clock moving between two of them, answer
    /// as the same commands run each from its frame, which hash every key
    /// themselves; and both nodes hold the same keys at the end of each.
    #[test]
    fn random_batches_answer_as_their_commands_do_one_by_one() {
        let (batched, single) = (plane(), plane());
        let mut state = 47u64;
        let mut roll = |below: u64| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            ((state >> 33) % below) as usize
        };
        // A value read: a bulk reply, which no missing key's and no error is.
        let value = format!("Bytes([{}, ", b'$');
        let (mut now, mut values) = (0, 0);
        for round in 0..400 {
            let owned: Vec<_> = (0..=roll(24)).map(|_| random_command(&mut roll)).collect();
            let commands: Vec<(u8, Vec<&[u8]>)> = owned
                .iter()
                .map(|(cmd, argv)| (*cmd, argv.iter().map(Vec::as_slice).collect()))
                .chain([(0x02, vec![&b"DBSIZE"[..]]), (0x12, vec![&b"DBSIZE"[..]])])
                .collect();
            now += roll(3) as u64 * 1_000_000;
            let frames = frames(&commands);
            let answers = [(&batched, true), (&single, false)].map(|(plane, stages)| {
                plane.shared.now.set(Nanos(now));
                replies(plane, stages, &frames)
            });
            assert_eq!(answers[0].len(), commands.len());
            for (at, command) in commands.iter().enumerate() {
                assert_eq!(answers[0][at], answers[1][at], "round {round}, op {at}: {command:?}");
                values += usize::from(answers[0][at].1.contains(&value));
            }
        }
        assert!(values > 200, "VACUOUS: {values} values read");
    }
}

#[cfg(test)]
mod fabric_batch_depth {
    use std::rc::Rc;

    use inf_fabric::{FabricToken, Mesh, MeshConfig, Op};
    use inf_foundation::KeySlot;
    use inf_store::{KeyspaceSeed, StoreConfig};

    use super::{
        CellId, Nanos, NodeInfo, NoopObserver, ReplyStream, ServerPlane, handle_fabric_op,
        stage_or_handle,
    };

    /// F-L18-06 (review of 2026-08-30): the data plane never recurses on
    /// `Op::Batch`. The codec refuses a nested batch on the wire
    /// (`CodecError::NestedBatch`); this proves the plane holds the bound
    /// on its own — an in-process nested batch (a future sim backend, a
    /// batching optimisation) is dropped whole and counted, on both the
    /// inline and the apply-prefetch drain paths. Pre-fix: each level of
    /// nesting was one more `handle_fabric_op` frame — 100 000 deep
    /// overflowed the stack.
    #[test]
    fn a_nested_batch_is_dropped_whole_never_recursed() {
        const DEPTH: usize = 100_000;
        let mut fabrics = Mesh::new(2, MeshConfig::default());
        let fabric = fabrics.remove(0);
        let (fixture_node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let (plane, _serve_mark, _timer_set, _executor) =
            ServerPlane::<_, crate::StdSegmentFs>::new(
                CellId(0),
                2,
                -1,
                KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() },
                fabric,
                Rc::new(fixture_node),
                admission,
                NoopObserver,
                false,
            )
            .expect("the server's timer owners fit their cap");
        let shared = &plane.shared;
        let key: &[u8] = b"k";
        let nested = |depth: usize| {
            let mut op = Op::Read { token: FabricToken(7), slot: KeySlot::of_key(key), key };
            for _ in 0..depth {
                op = Op::Batch { ops: vec![op] };
            }
            op
        };
        for prefetch in [false, true] {
            let (mut scratch, mut staged, mut orphans) =
                (ReplyStream::new(Vec::new()), Vec::new(), 0u64);
            let (mut stage, mut stage_bytes) = (Vec::new(), Vec::new());
            let op = nested(DEPTH);
            if prefetch {
                stage_or_handle(
                    shared,
                    Nanos(0),
                    CellId(1),
                    op,
                    &mut stage,
                    &mut stage_bytes,
                    &mut scratch,
                    &mut staged,
                    &mut orphans,
                );
            } else {
                handle_fabric_op(
                    shared,
                    Nanos(0),
                    CellId(1),
                    op,
                    &mut scratch,
                    &mut staged,
                    &mut orphans,
                );
            }
            assert!(staged.is_empty() && stage.is_empty(), "prefetch={prefetch}: {}", staged.len());
            let dropped = shared.nested_batch_ops_dropped.get();
            assert_eq!(dropped, if prefetch { 2 } else { 1 }, "one leaf per nested tree");
            // The legal shape still executes: one level, one leaf, one reply.
            let op = nested(1);
            if prefetch {
                stage_or_handle(
                    shared,
                    Nanos(0),
                    CellId(1),
                    op,
                    &mut stage,
                    &mut stage_bytes,
                    &mut scratch,
                    &mut staged,
                    &mut orphans,
                );
                super::flush_apply_stage(
                    shared,
                    &mut stage,
                    &mut stage_bytes,
                    &mut scratch,
                    &mut staged,
                );
            } else {
                handle_fabric_op(
                    shared,
                    Nanos(0),
                    CellId(1),
                    op,
                    &mut scratch,
                    &mut staged,
                    &mut orphans,
                );
            }
            assert_eq!(staged.len(), 1, "prefetch={prefetch}");
        }
    }

    /// A progress frame or a `StreamReady` reaching a cell with no stream
    /// table is counted, answers nothing, and a `StreamReady` completes its
    /// gate with the fabric refusal (ADR-0212 D4).
    #[test]
    fn a_progress_frame_without_a_stream_table_is_counted_and_dropped() {
        let mut fabrics = Mesh::new(2, MeshConfig::default());
        let fabric = fabrics.remove(0);
        let (fixture_node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
        let (plane, _serve_mark, _timer_set, _executor) =
            ServerPlane::<_, crate::StdSegmentFs>::new(
                CellId(0),
                2,
                -1,
                KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() },
                fabric,
                Rc::new(fixture_node),
                admission,
                NoopObserver,
                false,
            )
            .expect("the server's timer owners fit their cap");
        let shared = &plane.shared;
        let stream = inf_fabric::StreamId {
            request_token: FabricToken(7),
            owner_generation: std::num::NonZeroU64::MIN,
        };
        let progress = inf_fabric::ProgressToken(1);
        let step = Op::StreamStep {
            progress,
            stream,
            sequence: 0,
            action: inf_fabric::StreamAction::Next,
        };
        let result = Op::StreamResult {
            progress,
            stream,
            sequence: 0,
            result: inf_fabric::StreamResult::Stale,
        };
        let (mut scratch, mut staged, mut orphans) =
            (ReplyStream::new(Vec::new()), Vec::new(), 0u64);
        for op in [step, result] {
            handle_fabric_op(
                shared,
                Nanos(0),
                CellId(1),
                op,
                &mut scratch,
                &mut staged,
                &mut orphans,
            );
        }
        assert!(staged.is_empty(), "nothing answered");
        assert_eq!(shared.stream_ops_unowned.get(), 2);
        let ready = inf_fabric::Outcome::StreamReady {
            stream,
            length: inf_fabric::StreamLength::Unmeasured,
        };
        let owned = super::owned_outcome(shared, ready);
        assert!(matches!(owned, super::OwnedOutcome::Err(super::ErrCode::Unknown(0))), "{owned:?}");
        assert_eq!(shared.stream_ops_unowned.get(), 3);
    }
}

/// The store a client's remote apply executes in, which a stream it opens
/// reads.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "doc"), allow(dead_code, reason = "a slim build opens no stream"))]
enum MarkStore {
    Db(u16),
    Ns(NsId),
}

/// A client's remote apply, `Apply` or `ApplyNs`, executed under the
/// fabric-origin mark, so `JSON.GET`'s whole form may open a stream: the
/// execution takes the mark for a row flagged `STREAMED` alone, the column
/// by which its origin took the connection's entry before the send
/// (ADR-0229 D5). A program's apply never streams. The one arm both ops
/// take; the stream it opened, if any, with its frame's bytes.
fn under_mark<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static, R>(
    shared: &Shared<O, F>,
    token: FabricToken,
    store: MarkStore,
    program: bool,
    execute: impl FnOnce() -> R,
) -> (R, Option<(inf_fabric::StreamId, u64)>) {
    #[cfg(feature = "doc")]
    if !program {
        let lent = match store {
            MarkStore::Db(db) => inf_store::Lent::Db(usize::from(db)),
            MarkStore::Ns(ns) => inf_store::Lent::Named(ns),
        };
        return shared.producer.under_mark(token, lent, execute);
    }
    let _ = (shared, token, store, program);
    (execute(), None)
}
