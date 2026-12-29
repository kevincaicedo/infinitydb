//! `JSON.*` command family (M3-S11/S12; ADR-0041): argv → path programs
//! (through the per-cell S10 cache) → document reads/mutations → RESP
//! replies.
//!
//! Reply shapes follow ADR-0041 D7: `$`-mode reads/replies wrap match
//! sets (`JSON.GET` in JSON text; `STRAPPEND`-class in RESP arrays with
//! nulls for skipped matches); legacy paths answer single values — first
//! match for reads, last applied for mutations — and error when nothing
//! matches. Optional paths default to legacy root `.` (the RedisJSON v1
//! heritage). Every shape and error string here is pinned locally; the
//! S21 redis-stack corpus byte-diffs both protocols, and every accepted
//! divergence lives in its checked allowlist.
//!
//! Mutations validate before they apply, end-to-end: `inf_doc::apply`
//! validates the whole match set before producing bytes, and the store
//! rewrite (`json_replace` — one version bump) happens only when an edit
//! actually applied. A failed command leaves value, version, and
//! accounting untouched; a no-op command (all matches skipped) never
//! rewrites.
//!
//! Every reply is written through one [`JsonReply`] and charged to one
//! `doc-max-reply-bytes` account (ADR-0099 A1). A path mutation builds its
//! whole reply inside [`commit_delta`] before its commit, so a reply over
//! the account refuses before anything changed; a reply known only after
//! its effect reserves its fixed shape's maximum before that effect.
//!
//! Every loop over document data a command runs is charged to its one
//! [`EntryMeter`] (ADR-0217 D6), which the reply carries; a spent meter is
//! the command's error, before anything is written.

mod path;
mod reply;

use std::num::NonZeroU32;

use inf_doc::apply::{ApplyError, ApplyOp, ApplyOutcome, MatchResult, Number};
use inf_doc::path::{EntryMeter, EvalError, EvalLimits, Evaluation, FilteredError, PathProgram};
use inf_doc::ser::{Reply, ReplyTooLarge, SerializeOpts};
use inf_doc::{
    CanonicalDoc, DeltaOpcode, MatchArr, MatchObj, MatchValue, TapeDoc, encode_apply_op,
};
use inf_foundation::time::Nanos;
use inf_store::{
    CellStore, JsonRead, JsonScalarPatch, JsonSetOptions, JsonSetOutcome, OpError, SetCond,
    SetExpire, StoreMut,
};
use inf_wire::{CommandId, Domain, FixedShape, Protocol, Refusal, RespWriter};
use path::{CommandPaths, EditLog, JsonPath};

use crate::exec::{Argv, ConnCx, DocLogAdmission, NodeInfo, parse_i64};
use crate::plane::{StreamMark, WholeOpen};
pub(crate) use reply::REPLY_TOO_LARGE;
use reply::{
    FixedReservation, FixedValue, JsonReply, ReplyBuild, ReplyError, ReplyStop, ReplyVerdict,
    Settled,
};

/// Mutating members of the family. The durable plane uses this metadata
/// classification for full-image admission before the command runs.
pub(crate) fn is_json_write(id: CommandId) -> bool {
    matches!(
        id,
        CommandId::JsonSet
            | CommandId::JsonDel
            | CommandId::JsonForget
            | CommandId::JsonNumIncrBy
            | CommandId::JsonNumMultBy
            | CommandId::JsonStrAppend
            | CommandId::JsonToggle
            | CommandId::JsonClear
            | CommandId::JsonArrAppend
            | CommandId::JsonArrInsert
            | CommandId::JsonArrPop
            | CommandId::JsonArrTrim
            | CommandId::JsonMerge
    )
}

/// One command's logical document effect. The cell is single-threaded and
/// consumes this scratch immediately after execution; owned operands are
/// encoded once into a recycled buffer, while `PathProgram` clones share
/// immutable `Rc` bytes (ADR-0043 D2).
#[derive(Debug, Default)]
pub(crate) struct DocLogScratch {
    pub(crate) intent: DocLogIntent,
    pub(crate) operand: Vec<u8>,
}

#[derive(Debug, Default)]
pub(crate) enum DocLogIntent {
    #[default]
    None,
    Delete,
    Full,
    Delta {
        program: PathProgram,
        opcode: DeltaOpcode,
        /// A delta record counts at least one match: the log decoder
        /// refuses zero (ADR-0043 D3).
        match_count: NonZeroU32,
    },
}

impl DocLogScratch {
    pub(crate) fn clear(&mut self) {
        self.intent = DocLogIntent::None;
        self.operand.clear();
    }

    #[inline]
    pub(crate) fn bytes(&self) -> usize {
        self.operand.capacity()
    }

    fn delete(&mut self) {
        self.intent = DocLogIntent::Delete;
        self.operand.clear();
    }

    fn full(&mut self) {
        self.intent = DocLogIntent::Full;
        self.operand.clear();
    }

    fn delta(&mut self, program: &PathProgram, op: &ApplyOp<'_>, match_count: NonZeroU32) {
        let opcode = encode_apply_op(op, &mut self.operand);
        self.intent = DocLogIntent::Delta { program: program.clone(), opcode, match_count };
    }
}

#[inline]
fn capture_full(cx: &ConnCx) {
    if cx.node.doc_log_admission.get().is_some() {
        cx.node.doc_log.borrow_mut().full();
    }
}

#[inline]
fn capture_delete(cx: &ConnCx) {
    if cx.node.doc_log_admission.get().is_some() {
        cx.node.doc_log.borrow_mut().delete();
    }
}

#[inline]
fn capture_delta(cx: &ConnCx, program: &PathProgram, op: &ApplyOp<'_>, match_count: NonZeroU32) {
    if cx.node.doc_log_admission.get().is_some() {
        cx.node.doc_log.borrow_mut().delta(program, op, match_count);
    }
}

/// Exact late admission for an already-planned canonical post-image.
/// The ordinary argv/current-image estimate runs before execution; this
/// check handles the only shape it cannot bound tightly without running
/// the semantic planner first: one operand replicated over many matches.
/// It runs before store commit, so refusal leaves state/version/cadence
/// untouched. The expiry record is reserved conservatively even when the
/// current document has no TTL, so it is part of what an empty buffer must
/// hold: refused `-BUSY` for it, a document would be refused at every retry.
/// A refusal is returned, not written: the caller's reply rolls back before
/// the line is answered (ADR-0099 A1).
fn durable_full_fits(cx: &ConnCx, key: &[u8], idoc: &[u8]) -> Result<(), ReplyError<'static>> {
    let Some(admission) = cx.node.doc_log_admission.get() else {
        return Ok(());
    };
    // Cleared for non-JSON writes and numbered dbs across two files; a
    // miss here means nothing to fit, never a cell panic.
    let Some(ns) = cx.ns.named() else { return Ok(()) };
    let full = inf_log::RecordView::DocFull {
        ns,
        key,
        lineage: inf_log::DocLineage::FIRST,
        version: 0,
        idoc,
    }
    .encoded_len();
    let expiry = inf_log::RecordView::ExpireAt { ns, at_unix_ms: u64::MAX, key }.encoded_len();
    let whole = full.saturating_add(expiry);
    if whole > admission.record_max {
        return Err(ReplyError::Line("ERR document too large for durable log staging"));
    }
    // Canary: a document the buffer has no room for goes on, and is not logged.
    if whole > admission.budget && cfg!(inf_canary_log_doc_late_check_ignored) {
        cx.node.doc_log_admission.set(None);
        return Ok(());
    }
    if whole > admission.budget {
        // Counted with the owner-side admission refusals
        // (`log_admission_busy`): same typed reply, same
        // invisible-to-staging pre-check shape.
        cx.node.log_admission_busy.set(cx.node.log_admission_busy.get() + 1);
        cx.node.doc_log_admission.set(Some(DocLogAdmission { refused: true, ..admission }));
        return Err(ReplyError::Line(crate::durable::STAGING_BUSY_ERROR));
    }
    cx.node.doc_log_admission.set(Some(DocLogAdmission { passed: whole, ..admission }));
    Ok(())
}

#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column handler")]
pub(crate) fn execute_json(
    id: CommandId,
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    w: &mut RespWriter<'_>,
) {
    // The store's namespace's path entry limit, else the ceiling (ADR-0244
    // D1). The planted canary starts every command at the ceiling.
    let entries_max = if cfg!(inf_canary_ns_limit_ignored) {
        inf_doc::limits::PATH_WALK_ENTRIES_MAX
    } else {
        store.doc_max_path_entries()
    };
    #[allow(clippy::disallowed_methods, reason = "meter: one a command on its cell (ADR-0217 D6)")]
    let meter = EntryMeter::with_limit(entries_max);
    let reply = JsonReply::open(w, store.doc_reply_limit(), meter);
    let settled = match id {
        CommandId::JsonSet => set(argv, store, cx, now, reply),
        CommandId::JsonGet => get(argv, store, cx, now, reply),
        CommandId::JsonMget => mget(argv, store, cx, now, reply),
        CommandId::JsonDel | CommandId::JsonForget => del(argv, store, cx, now, reply),
        CommandId::JsonType => type_of(argv, store, cx, now, reply),
        CommandId::JsonNumIncrBy | CommandId::JsonNumMultBy => {
            num_op(id, argv, store, cx, now, reply)
        }
        CommandId::JsonStrAppend => str_append(argv, store, cx, now, reply),
        CommandId::JsonStrLen => str_len(argv, store, cx, now, reply),
        CommandId::JsonToggle => toggle(argv, store, cx, now, reply),
        CommandId::JsonClear => clear(argv, store, cx, now, reply),
        CommandId::JsonArrAppend => arr_append(argv, store, cx, now, reply),
        CommandId::JsonArrInsert => arr_insert(argv, store, cx, now, reply),
        CommandId::JsonArrIndex => arr_index(argv, store, cx, now, reply),
        CommandId::JsonArrLen => arr_len(argv, store, cx, now, reply),
        CommandId::JsonArrPop => arr_pop(argv, store, cx, now, reply),
        CommandId::JsonArrTrim => arr_trim(argv, store, cx, now, reply),
        CommandId::JsonObjKeys => obj_keys(argv, store, cx, now, reply),
        CommandId::JsonObjLen => obj_len(argv, store, cx, now, reply),
        CommandId::JsonMerge => merge(argv, store, cx, now, reply),
        CommandId::JsonDebug => debug(argv, store, now, reply),
        _ => unreachable!("execute_db routes exactly the JSON family here"),
    };
    debug_assert!(
        settled.refusals() == 0 || settled.verdict() != ReplyVerdict::Declined,
        "a declined reply refused nothing"
    );
    fold_reply_refusals(&cx.node, settled.refusals(), settled.refused_bytes());
    let walks_refused = &cx.node.json_path_walks_refused_cell;
    walks_refused.set(walks_refused.get().saturating_add(settled.walks_refused()));
    let fuel_refused = &cx.node.json_path_filter_fuel_refused_cell;
    fuel_refused.set(fuel_refused.get().saturating_add(settled.filter_fuel_refused()));
}

/// The one fold of a reply's refusal figures into this cell's counters
/// (ADR-0099 A1; ADR-0173 D1): a handler's reply on its owner, or a
/// cross-cell `JSON.MGET` the coordinator's account refused. Both saturate:
/// they are lifetime metrics, and no accounting reads them.
pub(crate) fn fold_reply_refusals(node: &NodeInfo, refusals: u64, refused_bytes: u64) {
    let count = node.json_reply_refusals_cell.get();
    node.json_reply_refusals_cell.set(count.saturating_add(refusals));
    let bytes = node.json_reply_refused_bytes_cell.get();
    node.json_reply_refused_bytes_cell.set(bytes.saturating_add(refused_bytes));
}

// ---- JSON.DEBUG -------------------------------------------------------------

fn debug(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    if !argv.arg(1).eq_ignore_ascii_case(b"MEMORY") {
        return reply.decline(ReplyError::Line("ERR unknown JSON.DEBUG subcommand"));
    }
    match store.json_memory_usage(argv.arg(2), now) {
        Ok(Some(bytes)) => {
            let bytes = i64::try_from(bytes).expect("one document is bounded far below i64::MAX");
            answer(reply, |reply| reply.int(bytes))
        }
        Ok(None) => answer(reply, JsonReply::null),
        Err(error) => reply.decline(ReplyError::Op(error)),
    }
}

// ---- shared plumbing --------------------------------------------------------

/// A reply that is one charged write and no effect.
fn answer<'w, 'b>(
    mut reply: JsonReply<'w, 'b>,
    write: impl FnOnce(&mut JsonReply<'w, 'b>) -> Result<(), ReplyTooLarge>,
) -> Settled {
    let built = write(&mut reply).map_err(ReplyStop::from);
    reply.settle(built)
}

/// Compile through the per-cell cache (S10), cloning the path out of the
/// cache borrow. A program owns cell-local `Rc` bytes, so a cache hit clone
/// is allocation-free without holding the `RefCell` guard across later
/// command work (ADR-0043 D1); a filter path's VMs are built here, before
/// any read, once a distinct filter path a command (`CommandPaths`,
/// ADR-0246 D3).
fn compile(store: &CellStore, cx: &ConnCx, text: &[u8]) -> Result<JsonPath, ReplyError<'static>> {
    let mut cache = cx.node.path_cache.borrow_mut();
    match cache.get_or_compile(text, store.doc_max_path_bytes()) {
        Ok(compiled) => JsonPath::new(compiled),
        Err(error) => Err(ReplyError::Path(error)),
    }
}

/// The scalar lane's one-match delta: only a plain program reaches it.
fn capture_probed(cx: &ConnCx, program: &JsonPath, op: &ApplyOp<'_>) {
    match program.log() {
        EditLog::Delta(program) => capture_delta(cx, program, op, NonZeroU32::MIN),
        EditLog::Full => capture_full(cx),
    }
}

/// The scalar patch lane (ADR-0043 D1) over a plain program; a filter path
/// takes the general apply, as an `Unsupported` probe does. So does an edit
/// whose estimate bounds nothing: the lane patches before any late check, and
/// its document may be due to be staged whole.
fn scalar_probe(
    cx: &ConnCx,
    store: &mut StoreMut<'_>,
    key: &[u8],
    program: &JsonPath,
    op: &ApplyOp<'_>,
    now: Nanos,
) -> Result<Option<JsonScalarPatch>, OpError> {
    let late = cx.node.doc_log_admission.get().is_some_and(|admission| admission.late);
    match program.plain().filter(|_| !late) {
        Some(program) => store.json_patch_scalar(key, program, op, now),
        None => Ok(Some(JsonScalarPatch::Unsupported(inf_doc::Unapplied::not_probed()))),
    }
}

fn eval_limits(store: &CellStore) -> EvalLimits {
    EvalLimits { max_matches: store.doc_max_path_matches() }
}

/// Parse a JSON value argument with the target store's resolved limits
/// (ADR-0039 D5's per-namespace resolution) into the recycled per-cell
/// ingest buffer (the S05 lever-G seam). The receipt borrows `out` and is
/// what a store sink takes (ADR-0169 D4).
fn parse_value<'o>(
    store: &CellStore,
    cx: &ConnCx,
    text: &[u8],
    out: &'o mut Vec<u8>,
) -> Result<CanonicalDoc<'o>, ReplyError<'static>> {
    let mut parser = cx.node.json_parser.borrow_mut();
    parser.set_limits(store.doc_parse_limits());
    parser.parse_into(text, out).map_err(ReplyError::Json)
}

const MISSING_KEY: &str = "ERR could not perform this operation on a key that doesn't exist";
const CREATE_AT_ROOT: &str = "ERR new objects must be created at the root";

/// A document read for a read command: `None` when the key is missing.
fn read_doc<'s>(
    store: &'s mut StoreMut<'_>,
    key: &[u8],
    now: Nanos,
) -> Result<Option<JsonRead<'s>>, ReplyError<'static>> {
    store.json_get(key, now).map_err(ReplyError::Op)
}

/// Freeze a document's plain canonical bytes for a path mutation; a
/// missing key answers `missing`. The freeze copy is the interim ADR-0041
/// D5 backend (S16 owns the in-place fast path).
fn frozen_doc(
    store: &mut StoreMut<'_>,
    key: &[u8],
    now: Nanos,
    missing: &'static str,
) -> Result<Vec<u8>, ReplyError<'static>> {
    match store.json_freeze(key, now) {
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Err(ReplyError::Line(missing)),
        Err(error) => Err(ReplyError::Op(error)),
    }
}

/// One planned path edit, ready to commit.
struct PathEdit<'e> {
    key: &'e [u8],
    /// A delta's program, or a filter path's full image (ADR-0246 I4).
    log: EditLog<'e>,
    op: &'e ApplyOp<'e>,
    outcome: &'e ApplyOutcome,
}

/// A path edit's commit step (ADR-0099 A1). The refusal is returned, not
/// written: the built reply rolls back before the line is answered.
enum CommitOutcome {
    Committed,
    /// No match applied: no bytes, no version bump, no record.
    NoEdit,
    Refused(ReplyError<'static>),
}

/// Commit a mutation outcome: the staging admission, then the rewrite and
/// one version bump when an edit applied (ADR-0041 D8).
fn commit(store: &mut StoreMut<'_>, edit: &PathEdit<'_>, cx: &ConnCx, now: Nanos) -> CommitOutcome {
    let Some(document) = &edit.outcome.document else { return CommitOutcome::NoEdit };
    if let Err(error) = durable_full_fits(cx, edit.key, document.as_bytes()) {
        return CommitOutcome::Refused(error);
    }
    match store.json_replace(edit.key, document, now) {
        Ok(replaced) => {
            debug_assert!(replaced, "the key was resolved by the freeze above");
            // A delta's match count is a nonzero u32 replay witness
            // (ADR-0043 D3). A match set that cannot be one logs the full
            // post-image, the other record D5 allows for a path edit and
            // the one the fit check above admitted.
            let match_count = u32::try_from(edit.outcome.results.len()).ok();
            match (edit.log, match_count.and_then(NonZeroU32::new)) {
                (EditLog::Delta(program), Some(match_count)) => {
                    capture_delta(cx, program, edit.op, match_count);
                }
                (EditLog::Delta(_), None) | (EditLog::Full, _) => capture_full(cx),
            }
            CommitOutcome::Committed
        }
        Err(error) => CommitOutcome::Refused(ReplyError::Op(error)),
    }
}

/// Build a path mutation's whole reply, then commit its edit (ADR-0099 A1's
/// transition table): a builder that refuses or declines leaves no effect,
/// and a commit refusal rolls the built reply back and answers its own
/// line. No-op outcomes remain absent from the log, matching the version
/// rule: no bytes, no bump, no record.
fn commit_delta<'w, 'b, 'a>(
    mut reply: JsonReply<'w, 'b>,
    edit: &PathEdit<'_>,
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    build: impl FnOnce(&mut JsonReply<'w, 'b>) -> ReplyBuild<'a>,
) -> Settled {
    // The planted canary runs the effect before the builder; the reply
    // oracle must see a refusal that changed the document.
    let effect_first = cfg!(inf_canary_json_reply_after_effect);
    let early = effect_first.then(|| commit(store, edit, cx, now));
    if let Err(stop) = build(&mut reply) {
        return reply.settle(Err(stop));
    }
    let outcome = match early {
        Some(outcome) => outcome,
        None => commit(store, edit, cx, now),
    };
    match outcome {
        CommitOutcome::Committed | CommitOutcome::NoEdit => reply.finish(),
        CommitOutcome::Refused(error) => reply.decline(error),
    }
}

/// The last applied (non-skipped) match in raw order — the legacy
/// single-value mutation reply (ADR-0041 D7; S21 oracle-verified).
fn last_applied(results: &[MatchResult]) -> Option<MatchResult> {
    results.iter().rev().find(|r| !matches!(r, MatchResult::Skipped)).copied()
}

// ---- JSON.SET ---------------------------------------------------------------

fn set(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    let cond = match argv.len() {
        4 => SetCond::Always,
        5 if argv.arg(4).eq_ignore_ascii_case(b"NX") => SetCond::IfAbsent,
        5 if argv.arg(4).eq_ignore_ascii_case(b"XX") => SetCond::IfPresent,
        _ => return reply.decline(ReplyError::Line("ERR syntax error")),
    };
    let (key, path) = (argv.arg(1), argv.arg(2));
    let program = match compile(store, cx, path) {
        Ok(program) => program,
        Err(error) => return reply.decline(error),
    };
    let mut buf = cx.node.json_ingest_buf.take();
    let settled = match parse_value(store, cx, argv.arg(3), &mut buf) {
        Ok(idoc) if program.is_root() => set_root(reply, store, key, cond, &idoc, cx, now),
        Ok(idoc) => {
            let target = SetTarget { key, path, cond, idoc: &idoc };
            set_path(reply, store, &target, program, cx, now)
        }
        Err(error) => reply.decline(error),
    };
    cx.node.json_ingest_buf.replace(buf);
    settled
}

/// A root set is a post-image (`json_set`) whose reply is known only after
/// it: the `Status` shape is reserved before the store call. Root TTL
/// semantics: preserved (the key is replaced, not recreated).
fn set_root(
    reply: JsonReply<'_, '_>,
    store: &mut StoreMut<'_>,
    key: &[u8],
    cond: SetCond,
    idoc: &CanonicalDoc<'_>,
    cx: &ConnCx,
    now: Nanos,
) -> Settled {
    let fixed = match reply.reserve_fixed(FixedShape::Status) {
        FixedReservation::Reserved(fixed) => fixed,
        FixedReservation::Refused(settled) => return settled,
    };
    if let Err(error) = durable_full_fits(cx, key, idoc.as_bytes()) {
        return fixed.decline(error);
    }
    let opts = JsonSetOptions { cond, expire: SetExpire::Keep };
    match store.json_set(key, idoc, opts, now) {
        Ok(JsonSetOutcome::Applied) => {
            capture_full(cx);
            fixed.write(FixedValue::Ok)
        }
        Ok(JsonSetOutcome::Skipped) => fixed.write(FixedValue::Null),
        // No document is left, so the log takes the key's delete, never a
        // post-image staging would look for (`SET`'s answer, `+OK`).
        Ok(JsonSetOutcome::Removed) => {
            capture_delete(cx);
            fixed.write(FixedValue::Ok)
        }
        Err(error) => fixed.decline(ReplyError::Op(error)),
    }
}

/// A path `JSON.SET` after parsing: its key, path text, program, condition
/// and parsed value.
struct SetTarget<'t> {
    key: &'t [u8],
    path: &'t [u8],
    cond: SetCond,
    idoc: &'t CanonicalDoc<'t>,
}

/// Path sets run replace-or-create per ADR-0041 D6.
fn set_path(
    mut reply: JsonReply<'_, '_>,
    store: &mut StoreMut<'_>,
    target: &SetTarget<'_>,
    mut program: JsonPath,
    cx: &ConnCx,
    now: Nanos,
) -> Settled {
    let frozen = match frozen_doc(store, target.key, now, CREATE_AT_ROOT) {
        Ok(frozen) => frozen,
        Err(error) => return reply.decline(error),
    };
    let doc = TapeDoc::from_validated_bytes(&frozen);
    let limits = eval_limits(store);
    let matches = match program.eval(doc.root(), &limits, reply.meter()) {
        Ok(matches) => matches,
        Err(error) => return reply.decline(error.into()),
    };
    let skipped = match target.cond {
        SetCond::IfAbsent => !matches.is_empty(),
        SetCond::IfPresent => matches.is_empty(),
        SetCond::Always => false,
    };
    if skipped {
        return answer(reply, JsonReply::null);
    }
    let fragment = target.idoc.body();
    if !matches.is_empty() {
        let op = ApplyOp::SetReplace { fragment };
        return set_apply(reply, store, target, &doc, &mut program, &op, cx, now);
    }
    // Creation: only a plain final child name creates, on every matched
    // parent object (ADR-0041 D6), the parent a cut of the compiled path.
    let Some((mut parent, name)) = program.into_parent() else {
        return reply.decline(ReplyError::PathMissing(target.path));
    };
    let op = ApplyOp::SetMember { key: &name, fragment };
    set_apply(reply, store, target, &doc, &mut parent, &op, cx, now)
}

#[allow(clippy::too_many_arguments)]
fn set_apply(
    mut reply: JsonReply<'_, '_>,
    store: &mut StoreMut<'_>,
    target: &SetTarget<'_>,
    doc: &TapeDoc<'_>,
    program: &mut JsonPath,
    op: &ApplyOp<'_>,
    cx: &ConnCx,
    now: Nanos,
) -> Settled {
    let limits = eval_limits(store);
    match program.apply(doc, op, &limits, store.doc_limits(), reply.meter()) {
        Ok(outcome) if outcome.document.is_some() => {
            let edit = PathEdit { key: target.key, log: program.log(), op, outcome: &outcome };
            commit_delta(reply, &edit, store, cx, now, |reply| Ok(reply.ok()?))
        }
        // No eligible site (every parent skipped): the frozen
        // path-does-not-exist arm.
        Ok(_) => reply.decline(ReplyError::PathMissing(target.path)),
        Err(error) => reply.decline(error.into()),
    }
}

// ---- JSON.GET / JSON.MGET ---------------------------------------------------

/// Parsed `JSON.GET` argument tail: formatting options and the reply's
/// form.
struct GetArgs<'a> {
    opts: SerializeOpts<'a>,
    form: GetForm<'a>,
}

/// Which reply a `JSON.GET` asks for, a value of its parse (ADR-0229 D2):
/// `Whole`, no path or exactly the one path `.`, is the document's own
/// serialization, the one form a stream's emitter walks; `Path` is one `$`
/// path or path below the root and `Paths` several, each answered whole.
/// One path is held in place: the common command keeps no list.
enum GetForm<'a> {
    Whole,
    Path(&'a [u8]),
    Paths(Vec<&'a [u8]>),
}

impl<'a> GetForm<'a> {
    /// The form with one more path argument.
    fn with(self, path: &'a [u8]) -> GetForm<'a> {
        match self {
            GetForm::Whole => GetForm::Path(path),
            GetForm::Path(first) => GetForm::Paths(vec![first, path]),
            GetForm::Paths(mut paths) => {
                paths.push(path);
                GetForm::Paths(paths)
            }
        }
    }
}

/// The root's one legacy path: a `Whole` reply is its first match.
const WHOLE_PATH: &[u8] = b".";

/// The format options' bytes past which a `JSON.GET` is refused: a stream
/// keeps them for its life as its own bytes, which stay one maximum value
/// (ADR-0229 D9). Crossing: `ERR reply too large` before the store is read.
const GET_FORMAT_OPTIONS_BYTES_MAX: usize = inf_store::MAX_VAL_LEN;

fn parse_get_args<'a>(argv: &'a (impl Argv + ?Sized)) -> Result<GetArgs<'a>, ReplyError<'a>> {
    let mut opts = SerializeOpts::default();
    let mut form = GetForm::Whole;
    let mut i = 2;
    while i < argv.len() {
        let arg = argv.arg(i);
        let takes_value = arg.eq_ignore_ascii_case(b"INDENT")
            || arg.eq_ignore_ascii_case(b"NEWLINE")
            || arg.eq_ignore_ascii_case(b"SPACE");
        if takes_value {
            let Some(value) = (i + 1 < argv.len()).then(|| argv.arg(i + 1)) else {
                return Err(ReplyError::Line("ERR syntax error"));
            };
            if arg.eq_ignore_ascii_case(b"INDENT") {
                opts.indent = value;
            } else if arg.eq_ignore_ascii_case(b"NEWLINE") {
                opts.newline = value;
            } else {
                opts.space = value;
            }
            i += 2;
        } else if arg.eq_ignore_ascii_case(b"NOESCAPE") {
            i += 1; // Accepted and ignored (RedisJSON legacy no-op).
        } else {
            form = form.with(arg);
            i += 1;
        }
    }
    // Each option is one argument, so the sum cannot overflow.
    let options_bytes = opts.indent.len() + opts.newline.len() + opts.space.len();
    if options_bytes > GET_FORMAT_OPTIONS_BYTES_MAX {
        return Err(ReplyError::Line(REPLY_TOO_LARGE));
    }
    if let GetForm::Path(WHOLE_PATH) = form {
        form = GetForm::Whole;
    }
    Ok(GetArgs { opts, form })
}

fn get(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    mut reply: JsonReply<'_, '_>,
) -> Settled {
    let built = get_build(argv, store, cx, now, &mut reply);
    reply.settle(built)
}

fn get_build<'a>(
    argv: &'a (impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: &mut JsonReply<'_, '_>,
) -> ReplyBuild<'a> {
    let args = parse_get_args(argv)?;
    match &args.form {
        GetForm::Whole => get_one(WHOLE_PATH, &args, argv.arg(1), store, cx, now, reply),
        GetForm::Path(path) => get_one(path, &args, argv.arg(1), store, cx, now, reply),
        GetForm::Paths(paths) => get_many(paths, &args, argv.arg(1), store, cx, now, reply),
    }
}

/// One path's reply, the value of its match set: the common `JSON.GET`. Its
/// one program stands on the stack, and no list is made for it.
fn get_one<'a>(
    path: &'a [u8],
    args: &GetArgs<'_>,
    key: &[u8],
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: &mut JsonReply<'_, '_>,
) -> ReplyBuild<'a> {
    // Compiled before the store is touched: a refused path reads nothing.
    let mut program = compile(store, cx, path)?;
    if open_stream(args, store, key, cx, now)? {
        return Ok(());
    }
    let limits = eval_limits(store);
    let Some(read) = read_doc(store, key, now)? else {
        return Ok(reply.null()?);
    };
    let evaluation = program.eval(read.root, &limits, reply.meter())?;
    let Some(tree) = path_reply(program.is_legacy(), &evaluation) else {
        return Err(ReplyError::PathMissing(path).into());
    };
    reply.reply_tree(&tree, &args.opts)
}

/// Several paths' reply: an object of each path's match set, keyed by the
/// path texts.
fn get_many<'a>(
    paths: &[&'a [u8]],
    args: &GetArgs<'_>,
    key: &[u8],
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: &mut JsonReply<'_, '_>,
) -> ReplyBuild<'a> {
    // Compile every path before touching the store (cheap misses beat a
    // half-evaluated command), collecting owned programs; a repeated filter
    // path reads the VMs its first occurrence built (ADR-0246 D3).
    let mut programs = CommandPaths::with_capacity(paths.len());
    for &path in paths {
        programs.add(path, || compile(store, cx, path))?;
    }
    if open_stream(args, store, key, cx, now)? {
        return Ok(());
    }
    let limits = eval_limits(store);
    let Some(read) = read_doc(store, key, now)? else {
        return Ok(reply.null()?);
    };
    let mut evaluations = Vec::with_capacity(paths.len());
    for (at, &path) in paths.iter().enumerate() {
        let program = programs.argument(at);
        let evaluation = program.eval(read.root, &limits, reply.meter())?;
        let (is_legacy, is_empty) = (program.is_legacy(), evaluation.is_empty());
        evaluations.push((path, is_legacy, evaluation));
        if is_legacy && is_empty {
            // Its refusal, below, stands before any a later path would meet.
            break;
        }
    }
    let mut members: Vec<(&[u8], Reply<'_>)> = Vec::with_capacity(evaluations.len());
    for (path, is_legacy, evaluation) in &evaluations {
        let Some(tree) = path_reply(*is_legacy, evaluation) else {
            return Err(ReplyError::PathMissing(path).into());
        };
        members.push((path, tree));
    }
    reply.reply_tree(&Reply::Object(members), &args.opts)
}

/// Whether a remote `JSON.GET`'s reply is a stream, opened here on its owner
/// (ADR-0229 D2, D5): only the whole form, the document's own serialization,
/// and only under the fabric-origin mark, which a local read finds absent in
/// its caller's own code. Every form asks, so which one streams is decided
/// here alone.
#[inline]
fn open_stream(
    args: &GetArgs<'_>,
    store: &mut StoreMut<'_>,
    key: &[u8],
    cx: &ConnCx,
    now: Nanos,
) -> Result<bool, ReplyError<'static>> {
    match cx.stream.mark.as_deref() {
        None => Ok(false),
        Some(mark) => open_marked(mark, args, store, key, now),
    }
}

/// [`open_stream`] under the mark.
fn open_marked(
    mark: &StreamMark,
    args: &GetArgs<'_>,
    store: &mut StoreMut<'_>,
    key: &[u8],
    now: Nanos,
) -> Result<bool, ReplyError<'static>> {
    let streams = match args.form {
        // The plant: the whole form answered whole, an eager producer, so a
        // reader that pauses holds the reply in its connection's `out`.
        GetForm::Whole => !cfg!(inf_canary_reply_stream_answered_whole),
        // The plant: the open ignores the form, so a path's reply streams as
        // the whole document.
        GetForm::Path(_) | GetForm::Paths(_) => cfg!(inf_canary_reply_get_form_unread),
    };
    if !streams {
        return Ok(false);
    }
    match mark.open_whole(store, key, &args.opts, now) {
        WholeOpen::Opened => Ok(true),
        WholeOpen::Inline => Ok(false),
        WholeOpen::Refused => Err(ReplyError::Line(Refusal::CapacityBusy(Domain::Reply).render())),
    }
}

/// One path's reply subtree: `$` mode wraps every match in an array;
/// legacy answers the first match (reads — ADR-0041 D7), and none has none.
fn path_reply<'a>(is_legacy: bool, evaluation: &'a Evaluation<'_>) -> Option<Reply<'a>> {
    match is_legacy {
        true => evaluation.values().first().copied().map(Reply::Value),
        false => Some(Reply::Matches(evaluation.values())),
    }
}

fn mget(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    mut reply: JsonReply<'_, '_>,
) -> Settled {
    let path = argv.arg(argv.len() - 1);
    let program = match compile(store, cx, path) {
        Ok(program) => program,
        Err(error) => return reply.decline(error),
    };
    let mut program = program;
    let built = mget_build(argv, store, &mut program, now, &mut reply);
    reply.settle(built)
}

/// `JSON.MGET`'s array, every frame charged to the one account of the
/// whole reply (ADR-0173 D3): the header, then per key its match array or
/// a null. The first crossing write stops the build, and `settle` answers
/// the refusal in place of everything written.
fn mget_build(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    program: &mut JsonPath,
    now: Nanos,
    reply: &mut JsonReply<'_, '_>,
) -> ReplyBuild<'static> {
    let limits = eval_limits(store);
    reply.array_header(argv.len() - 2)?;
    for i in 1..argv.len() - 1 {
        // Per-key element: missing and non-document keys answer nil
        // (RedisJSON MGET semantics); legacy paths answer the first
        // match, `$` paths the full match array ("[]" when none). A null
        // is content, not a refusal.
        let evaluation = match store.json_get(argv.arg(i), now) {
            Ok(Some(read)) => match program.eval(read.root, &limits, reply.meter()) {
                Ok(evaluation) => Some(evaluation),
                // The cell's keys share one meter: its end is the command's
                // (ADR-0217 D6), never one key's null; so is a filter test's
                // fuel stop (ADR-0246 D4).
                Err(
                    error @ (FilteredError::Eval(EvalError::TooManyEntries) | FilteredError::Fuel),
                ) => {
                    return Err(error.into());
                }
                Err(FilteredError::Eval(EvalError::TooManyMatches)) => None,
            },
            Ok(None) | Err(_) => None,
        };
        let element = evaluation.as_ref().and_then(|kept| path_reply(program.is_legacy(), kept));
        match element {
            Some(tree) => reply.reply_tree(&tree, &SerializeOpts::default())?,
            None => reply.null()?,
        }
    }
    Ok(())
}

// ---- JSON.DEL / JSON.FORGET / JSON.TYPE --------------------------------------

fn del(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    mut reply: JsonReply<'_, '_>,
) -> Settled {
    let key = argv.arg(1);
    let path: &[u8] = if argv.len() > 2 { argv.arg(2) } else { b"." };
    let mut program = match compile(store, cx, path) {
        Ok(program) => program,
        Err(error) => return reply.decline(error),
    };
    if program.is_root() {
        return del_root(reply, store, key, cx, now);
    }
    let frozen = match store.json_freeze(key, now) {
        Ok(Some(frozen)) => frozen,
        // The plant: an absent key is refused, as the edits that need a
        // document refuse it.
        Ok(None) if cfg!(inf_canary_json_del_absent_refused) => {
            return reply.decline(ReplyError::Line(MISSING_KEY));
        }
        Ok(None) => return answer(reply, |reply| reply.int(0)),
        Err(error) => return reply.decline(ReplyError::Op(error)),
    };
    let doc = TapeDoc::from_validated_bytes(&frozen);
    let op = ApplyOp::Del;
    let limits = eval_limits(store);
    match program.apply(&doc, &op, &limits, store.doc_limits(), reply.meter()) {
        Ok(outcome) => {
            let applied = i64::from(outcome.applied);
            let edit = PathEdit { key, log: program.log(), op: &op, outcome: &outcome };
            commit_delta(reply, &edit, store, cx, now, |reply| Ok(reply.int(applied)?))
        }
        Err(error) => reply.decline(error.into()),
    }
}

/// Root deletion is key-level lifecycle (kernel-owned Delete record at
/// S17), never a path edit — after the type gate. Its count is known only
/// after the delete, so the `Count` shape is reserved first.
fn del_root(
    reply: JsonReply<'_, '_>,
    store: &mut StoreMut<'_>,
    key: &[u8],
    cx: &ConnCx,
    now: Nanos,
) -> Settled {
    match store.type_of(key, now) {
        Some(inf_store::TypeTag::JsonDoc) => {}
        Some(_) => return reply.decline(ReplyError::Op(OpError::WrongType)),
        None => return answer(reply, |reply| reply.int(0)),
    }
    // The planted canary deletes before it reserves; the reply oracle must
    // see a refused root delete whose key is gone.
    let early = cfg!(inf_canary_json_fixed_unreserved).then(|| store.del(key, now));
    let fixed = match reply.reserve_fixed(FixedShape::Count) {
        FixedReservation::Reserved(fixed) => fixed,
        FixedReservation::Refused(settled) => return settled,
    };
    let deleted = match early {
        Some(deleted) => deleted,
        None => store.del(key, now),
    };
    if deleted {
        capture_delete(cx);
    }
    fixed.write(FixedValue::Deleted(deleted))
}

fn type_of(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    mut reply: JsonReply<'_, '_>,
) -> Settled {
    let built = type_of_build(argv, store, cx, now, &mut reply);
    reply.settle(built)
}

fn type_of_build<'a>(
    argv: &'a (impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: &mut JsonReply<'_, '_>,
) -> ReplyBuild<'a> {
    let path: &[u8] = if argv.len() > 2 { argv.arg(2) } else { b"." };
    let mut program = compile(store, cx, path)?;
    let limits = eval_limits(store);
    let Some(read) = read_doc(store, argv.arg(1), now)? else {
        return Ok(reply.null()?);
    };
    let evaluation = program.eval(read.root, &limits, reply.meter())?;
    let values = evaluation.values();
    match (reply.protocol(), program.is_legacy()) {
        (Protocol::Resp2, true) => match values.first() {
            None => reply.null()?,
            Some(value) => reply.bulk(type_name(value).as_bytes())?,
        },
        (Protocol::Resp2, false) => {
            reply.array_header(values.len())?;
            for value in values {
                reply.bulk(type_name(value).as_bytes())?;
            }
        }
        (Protocol::Resp3, true) => {
            reply.array_header(1)?;
            match values.first() {
                None => reply.null()?,
                Some(value) => reply.bulk(type_name(value).as_bytes())?,
            }
        }
        (Protocol::Resp3, false) => {
            reply.array_header(values.len())?;
            for value in values {
                reply.array_header(1)?;
                reply.bulk(type_name(value).as_bytes())?;
            }
        }
    }
    Ok(())
}

fn type_name(value: &MatchValue<'_>) -> &'static str {
    match value {
        MatchValue::Null => "null",
        MatchValue::Bool(_) => "boolean",
        MatchValue::I64(_) => "integer",
        MatchValue::F64(_) => "number",
        MatchValue::Str(_) => "string",
        MatchValue::Obj(_) => "object",
        MatchValue::Arr(_) => "array",
    }
}

// ---- scalar mutations (M3-S12) ----------------------------------------------

/// `NUMINCRBY`/`NUMMULTBY`: the `Number` shape is reserved before the
/// in-place probe, which is the effect; `Unsupported` hands the account
/// back with the probe's proof, and the general path then carries the
/// fixed floor (ADR-0099 A1, "Fixed, then charged").
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column handler")]
fn num_op(
    id: CommandId,
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    let (key, path) = (argv.arg(1), argv.arg(2));
    let Some(operand) = parse_number_operand(argv.arg(3)) else {
        return reply.decline(ReplyError::Line("ERR value is not a number"));
    };
    let op = match id {
        CommandId::JsonNumIncrBy => ApplyOp::NumIncrBy(operand),
        _ => ApplyOp::NumMultBy(operand),
    };
    let mut program = match compile(store, cx, path) {
        Ok(program) => program,
        Err(error) => return reply.decline(error),
    };
    let fixed = match reply.reserve_fixed(FixedShape::Number) {
        FixedReservation::Reserved(fixed) => fixed,
        FixedReservation::Refused(settled) => return settled,
    };
    let legacy = program.is_legacy();
    let unapplied = match scalar_probe(cx, store, key, &program, &op, now) {
        Ok(Some(JsonScalarPatch::Number(number))) => {
            capture_probed(cx, &program, &op);
            return fixed.write(FixedValue::Number { legacy, number });
        }
        Ok(Some(JsonScalarPatch::Missing)) if legacy => {
            return fixed.decline(ReplyError::PathMissing(path));
        }
        Ok(Some(JsonScalarPatch::Missing)) => return fixed.write(FixedValue::NumberMissing),
        Ok(Some(JsonScalarPatch::Skipped)) if legacy => {
            return fixed.decline(ReplyError::NotContaining { path, noun: "a number" });
        }
        Ok(Some(JsonScalarPatch::Skipped)) => return fixed.write(FixedValue::NumberSkipped),
        Ok(Some(JsonScalarPatch::Unsupported(unapplied))) => unapplied,
        Ok(Some(JsonScalarPatch::Toggled(_))) => unreachable!("numeric probe returns a number"),
        Ok(None) => return fixed.decline(ReplyError::Line(MISSING_KEY)),
        Err(OpError::Overflow) => return fixed.decline(ReplyError::Apply(ApplyError::Overflow)),
        Err(OpError::NanOrInf) => return fixed.decline(ReplyError::Apply(ApplyError::NotANumber)),
        Err(error) => return fixed.decline(ReplyError::Op(error)),
    };
    let mut reply = fixed.reopen(unapplied);
    let outcome = match mutate_with(store, key, &mut program, &op, now, reply.meter()) {
        Ok(outcome) => outcome,
        Err(error) => return reply.decline(error),
    };
    let edit = PathEdit { key, log: program.log(), op: &op, outcome: &outcome };
    commit_delta(reply, &edit, store, cx, now, |reply| {
        number_reply(reply, path, legacy, &outcome.results)
    })
}

/// The general path's numeric reply: legacy answers the last applied
/// match (RESP3 wraps it in a one-element array); `$` mode answers every
/// match — RESP3 a native array, RESP2 one bulk of JSON text.
fn number_reply<'a>(
    reply: &mut JsonReply<'_, '_>,
    path: &'a [u8],
    legacy: bool,
    results: &[MatchResult],
) -> ReplyBuild<'a> {
    if legacy {
        return match last_applied(results) {
            Some(MatchResult::Num(number)) => {
                if reply.protocol() == Protocol::Resp3 {
                    reply.array_header(1)?;
                }
                Ok(reply.number(number)?)
            }
            Some(_) => unreachable!("numeric ops apply numbers"),
            None if results.is_empty() => Err(ReplyError::PathMissing(path).into()),
            None => Err(ReplyError::NotContaining { path, noun: "a number" }.into()),
        };
    }
    if reply.protocol() == Protocol::Resp3 {
        reply.array_header(results.len())?;
        for result in results {
            match number_of(result) {
                Some(number) => reply.number(number)?,
                None => reply.null()?,
            }
        }
        return Ok(());
    }
    let members = results
        .iter()
        .map(|result| match number_of(result) {
            Some(Number::I64(value)) => Reply::Value(MatchValue::I64(value)),
            Some(Number::F64(value)) => Reply::Value(MatchValue::F64(value)),
            None => Reply::Value(MatchValue::Null),
        })
        .collect();
    reply.reply_tree(&Reply::Array(members), &SerializeOpts::default())
}

fn number_of(result: &MatchResult) -> Option<Number> {
    match result {
        MatchResult::Num(number) => Some(*number),
        MatchResult::Skipped
        | MatchResult::Len(_)
        | MatchResult::Toggled(_)
        | MatchResult::Cleared
        | MatchResult::Removed
        | MatchResult::Set
        | MatchResult::Popped(_)
        | MatchResult::PoppedEmpty => None,
    }
}

/// Operand of NUMINCRBY/NUMMULTBY: a standalone JSON number token parsed
/// by the ingest parser's shared grammar without constructing an idoc.
fn parse_number_operand(text: &[u8]) -> Option<Number> {
    inf_doc::parse_number_token(text).ok()
}

fn str_append(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    mut reply: JsonReply<'_, '_>,
) -> Settled {
    let key = argv.arg(1);
    let (path, value): (&[u8], &[u8]) = if argv.len() == 3 {
        (b".", argv.arg(2)) // The RedisJSON-compatible implicit-root quirk.
    } else {
        (argv.arg(2), argv.arg(3))
    };
    // Default limits on purpose: the operand is one wire-bounded scalar;
    // the namespace's size limit binds the *result* below (`document too
    // large`), and parsing the operand under it would turn that refusal
    // into `value is not a string`.
    let mut parser = inf_doc::JsonParser::new();
    let Ok(operand_doc) = parser.parse(value) else {
        return reply.decline(ReplyError::Line("ERR value is not a string"));
    };
    let operand = TapeDoc::from_validated_bytes(&operand_doc);
    let MatchValue::Str(payload) = operand.root() else {
        return reply.decline(ReplyError::Line("ERR value is not a string"));
    };
    let mut text = Vec::with_capacity(payload.len());
    if let Err(error) = payload.copy_into(&mut text, reply.meter()) {
        return reply.decline(ReplyError::Eval(error));
    }
    let op = ApplyOp::StrAppend(&text);
    let count = PerMatchCount { noun: "a string", project: string_len_result };
    mutate_counting(reply, store, cx, key, path, &op, now, count)
}

fn string_len_result(result: &MatchResult) -> Option<i64> {
    match result {
        MatchResult::Len(n) => Some(*n as i64),
        MatchResult::Skipped
        | MatchResult::Num(_)
        | MatchResult::Toggled(_)
        | MatchResult::Cleared
        | MatchResult::Removed
        | MatchResult::Set
        | MatchResult::Popped(_)
        | MatchResult::PoppedEmpty => None,
    }
}

fn str_len(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    int_read(argv, store, cx, now, reply, "a string", |value, _meter| match value {
        MatchValue::Str(s) => Ok(Some(s.len() as u64)),
        MatchValue::Null
        | MatchValue::Bool(_)
        | MatchValue::I64(_)
        | MatchValue::F64(_)
        | MatchValue::Obj(_)
        | MatchValue::Arr(_) => Ok(None),
    })
}

/// The shared read-only per-match integer skeleton (`STRLEN`/`ARRLEN`/
/// `OBJLEN`): optional path defaults to legacy root; missing key answers
/// null; `$` mode arrays with nulls for inapplicable matches; legacy
/// answers the first match or the pinned `does not contain a {noun}`
/// error. A projection that loops charges the command's meter.
fn int_read(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    mut reply: JsonReply<'_, '_>,
    noun: &'static str,
    project: impl Fn(&MatchValue<'_>, &mut EntryMeter) -> Result<Option<u64>, EvalError>,
) -> Settled {
    let path: &[u8] = if argv.len() > 2 { argv.arg(2) } else { b"." };
    let built = int_read_build(argv, store, cx, now, &mut reply, (path, noun), project);
    reply.settle(built)
}

fn int_read_build<'a>(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: &mut JsonReply<'_, '_>,
    (path, noun): (&'a [u8], &'static str),
    project: impl Fn(&MatchValue<'_>, &mut EntryMeter) -> Result<Option<u64>, EvalError>,
) -> ReplyBuild<'a> {
    let mut program = compile(store, cx, path)?;
    let limits = eval_limits(store);
    let Some(read) = read_doc(store, argv.arg(1), now)? else {
        return Ok(reply.null()?);
    };
    let evaluation = program.eval(read.root, &limits, reply.meter())?;
    let values = evaluation.values();
    if program.is_legacy() {
        let Some(first) = values.first() else {
            return Err(ReplyError::PathMissing(path).into());
        };
        return match project(first, reply.meter())? {
            Some(n) => Ok(reply.int(count_int(n))?),
            None => Err(ReplyError::NotContaining { path, noun }.into()),
        };
    }
    reply.array_header(values.len())?;
    for value in values {
        match project(value, reply.meter())? {
            Some(n) => reply.int(count_int(n))?,
            None => reply.null()?,
        }
    }
    Ok(())
}

/// A document's counts and lengths are far below the integer reply's range.
fn count_int(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// `TOGGLE`: the `Toggle` shape is reserved before the in-place probe;
/// `Unsupported` reopens the account for the general path, which then
/// carries the fixed floor (ADR-0099 A1, "Fixed, then charged").
fn toggle(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    let key = argv.arg(1);
    let path: &[u8] = if argv.len() > 2 { argv.arg(2) } else { b"." };
    let op = ApplyOp::Toggle;
    let mut program = match compile(store, cx, path) {
        Ok(program) => program,
        Err(error) => return reply.decline(error),
    };
    let fixed = match reply.reserve_fixed(FixedShape::Toggle) {
        FixedReservation::Reserved(fixed) => fixed,
        FixedReservation::Refused(settled) => return settled,
    };
    let legacy = program.is_legacy();
    let unapplied = match scalar_probe(cx, store, key, &program, &op, now) {
        Ok(Some(JsonScalarPatch::Toggled(value))) => {
            capture_probed(cx, &program, &op);
            return fixed.write(FixedValue::Toggled { legacy, value });
        }
        Ok(Some(JsonScalarPatch::Missing)) if legacy => {
            return fixed.decline(ReplyError::PathMissing(path));
        }
        Ok(Some(JsonScalarPatch::Missing)) => return fixed.write(FixedValue::ToggleMissing),
        Ok(Some(JsonScalarPatch::Skipped)) if legacy => {
            return fixed.decline(ReplyError::NotContaining { path, noun: "a boolean" });
        }
        Ok(Some(JsonScalarPatch::Skipped)) => return fixed.write(FixedValue::ToggleSkipped),
        Ok(Some(JsonScalarPatch::Unsupported(unapplied))) => unapplied,
        Ok(Some(JsonScalarPatch::Number(_))) => unreachable!("toggle probe returns a boolean"),
        Ok(None) => return fixed.decline(ReplyError::Line(MISSING_KEY)),
        Err(error) => return fixed.decline(ReplyError::Op(error)),
    };
    let mut reply = fixed.reopen(unapplied);
    let outcome = match mutate_with(store, key, &mut program, &op, now, reply.meter()) {
        Ok(outcome) => outcome,
        Err(error) => return reply.decline(error),
    };
    let edit = PathEdit { key, log: program.log(), op: &op, outcome: &outcome };
    commit_delta(reply, &edit, store, cx, now, |reply| {
        toggle_reply(reply, path, legacy, &outcome.results)
    })
}

fn toggle_reply<'a>(
    reply: &mut JsonReply<'_, '_>,
    path: &'a [u8],
    legacy: bool,
    results: &[MatchResult],
) -> ReplyBuild<'a> {
    if legacy {
        return match last_applied(results) {
            Some(MatchResult::Toggled(value)) => {
                Ok(reply.bulk(if value { b"true" } else { b"false" })?)
            }
            Some(_) => unreachable!("toggle applies booleans"),
            None if results.is_empty() => Err(ReplyError::PathMissing(path).into()),
            None => Err(ReplyError::NotContaining { path, noun: "a boolean" }.into()),
        };
    }
    reply.array_header(results.len())?;
    for result in results {
        match result {
            MatchResult::Toggled(value) => reply.int(i64::from(*value))?,
            MatchResult::Skipped
            | MatchResult::Num(_)
            | MatchResult::Len(_)
            | MatchResult::Cleared
            | MatchResult::Removed
            | MatchResult::Set
            | MatchResult::Popped(_)
            | MatchResult::PoppedEmpty => reply.null()?,
        }
    }
    Ok(())
}

fn clear(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    mut reply: JsonReply<'_, '_>,
) -> Settled {
    let key = argv.arg(1);
    let path: &[u8] = if argv.len() > 2 { argv.arg(2) } else { b"." };
    let op = ApplyOp::Clear;
    let (program, outcome) = match mutate(store, cx, key, path, &op, now, reply.meter()) {
        Ok(planned) => planned,
        Err(error) => return reply.decline(error),
    };
    let applied = i64::from(outcome.applied);
    let edit = PathEdit { key, log: program.log(), op: &op, outcome: &outcome };
    commit_delta(reply, &edit, store, cx, now, |reply| Ok(reply.int(applied)?))
}

// ---- array ops (M3-S13, ADR-0042 D1–D4) ---------------------------------------

fn arr_append(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    let key = argv.arg(1);
    // The optional-path quirk (ADR-0042 D7): three arguments mean a
    // legacy root path and a single value — the STRAPPEND precedent.
    let (path, first_value): (&[u8], usize) =
        if argv.len() == 3 { (b".", 2) } else { (argv.arg(2), 3) };
    let operand = match parse_array_operand(store, cx, argv, first_value) {
        Ok(operand) => operand,
        Err(error) => return reply.decline(error),
    };
    let op = ApplyOp::ArrAppend { elements: &operand };
    mutate_counting(reply, store, cx, key, path, &op, now, ARRAY_LEN)
}

fn arr_insert(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    let (key, path) = (argv.arg(1), argv.arg(2));
    let Ok(index) = parse_i64(argv.arg(3)) else {
        return reply.decline(ReplyError::Line("ERR value is not an integer or out of range"));
    };
    let operand = match parse_array_operand(store, cx, argv, 4) {
        Ok(operand) => operand,
        Err(error) => return reply.decline(error),
    };
    let op = ApplyOp::ArrInsert { index, elements: &operand };
    mutate_counting(reply, store, cx, key, path, &op, now, ARRAY_LEN)
}

fn arr_trim(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    let (key, path) = (argv.arg(1), argv.arg(2));
    let (Ok(start), Ok(stop)) = (parse_i64(argv.arg(3)), parse_i64(argv.arg(4))) else {
        return reply.decline(ReplyError::Line("ERR value is not an integer or out of range"));
    };
    let op = ApplyOp::ArrTrim { start, stop };
    mutate_counting(reply, store, cx, key, path, &op, now, ARRAY_LEN)
}

const ARRAY_LEN: PerMatchCount = PerMatchCount { noun: "an array", project: array_len_result };

fn array_len_result(r: &MatchResult) -> Option<i64> {
    match r {
        MatchResult::Len(n) => Some(*n as i64),
        MatchResult::Skipped
        | MatchResult::Num(_)
        | MatchResult::Toggled(_)
        | MatchResult::Cleared
        | MatchResult::Removed
        | MatchResult::Set
        | MatchResult::Popped(_)
        | MatchResult::PoppedEmpty => None,
    }
}

fn arr_pop(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    mut reply: JsonReply<'_, '_>,
) -> Settled {
    let key = argv.arg(1);
    let path: &[u8] = if argv.len() > 2 { argv.arg(2) } else { b"." };
    let mut index = -1i64;
    if argv.len() > 3 {
        let Ok(parsed) = parse_i64(argv.arg(3)) else {
            return reply.decline(ReplyError::Line("ERR value is not an integer or out of range"));
        };
        index = parsed;
    }
    let mut program = match compile(store, cx, path) {
        Ok(program) => program,
        Err(error) => return reply.decline(error),
    };
    let frozen = match frozen_doc(store, key, now, MISSING_KEY) {
        Ok(frozen) => frozen,
        Err(error) => return reply.decline(error),
    };
    let doc = TapeDoc::from_validated_bytes(&frozen);
    let op = ApplyOp::ArrPop { index };
    let limits = eval_limits(store);
    let outcome = match program.apply(&doc, &op, &limits, store.doc_limits(), reply.meter()) {
        Ok(outcome) => outcome,
        Err(error) => return reply.decline(error.into()),
    };
    let legacy = program.is_legacy();
    let edit = PathEdit { key, log: program.log(), op: &op, outcome: &outcome };
    // The popped elements serialize from the frozen pre-image (`Popped`
    // offsets are meaningful only against it — ADR-0042 D4), inside
    // `commit_delta` and so before the pop commits (ADR-0099 A1).
    commit_delta(reply, &edit, store, cx, now, |reply| {
        pop_reply(reply, &doc, path, legacy, &outcome.results)
    })
}

fn pop_reply<'a>(
    reply: &mut JsonReply<'_, '_>,
    doc: &TapeDoc<'_>,
    path: &'a [u8],
    legacy: bool,
    results: &[MatchResult],
) -> ReplyBuild<'a> {
    let opts = SerializeOpts::default();
    if legacy {
        // Last array match wins: its popped value, or null when it was
        // empty; no array match at all takes the type/path error arms.
        let last_array = results
            .iter()
            .rev()
            .find(|r| matches!(r, MatchResult::Popped(_) | MatchResult::PoppedEmpty));
        return match last_array {
            Some(MatchResult::Popped(at)) => Ok(reply.document(doc.value_at(*at), &opts)?),
            Some(_) => Ok(reply.null()?),
            None if results.is_empty() => Err(ReplyError::PathMissing(path).into()),
            None => Err(ReplyError::NotContaining { path, noun: "an array" }.into()),
        };
    }
    reply.array_header(results.len())?;
    for result in results {
        match result {
            MatchResult::Popped(at) => reply.document(doc.value_at(*at), &opts)?,
            MatchResult::Skipped
            | MatchResult::Num(_)
            | MatchResult::Len(_)
            | MatchResult::Toggled(_)
            | MatchResult::Cleared
            | MatchResult::Removed
            | MatchResult::Set
            | MatchResult::PoppedEmpty => reply.null()?,
        }
    }
    Ok(())
}

fn arr_len(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    int_read(argv, store, cx, now, reply, "an array", |value, meter| match value {
        MatchValue::Arr(array) => Ok(Some(array.len(meter)?)),
        MatchValue::Null
        | MatchValue::Bool(_)
        | MatchValue::I64(_)
        | MatchValue::F64(_)
        | MatchValue::Str(_)
        | MatchValue::Obj(_) => Ok(None),
    })
}

/// The `ARRINDEX` needle: a scalar JSON value (ADR-0042 D3 — container
/// needles are rejected; number equality is numeric).
enum Needle {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Str(Vec<u8>),
}

/// `None` is a value that is no scalar. Default limits on purpose: a scalar
/// needle is wire-bounded and never stored.
fn parse_scalar_needle(text: &[u8], meter: &mut EntryMeter) -> Result<Option<Needle>, EvalError> {
    let mut parser = inf_doc::JsonParser::new();
    let Ok(idoc) = parser.parse(text) else { return Ok(None) };
    let doc = TapeDoc::from_validated_bytes(&idoc);
    Ok(Some(match doc.root() {
        MatchValue::Null => Needle::Null,
        MatchValue::Bool(b) => Needle::Bool(b),
        MatchValue::I64(v) => Needle::I64(v),
        MatchValue::F64(v) => Needle::F64(v),
        MatchValue::Str(s) => {
            let mut bytes = Vec::with_capacity(s.len());
            s.copy_into(&mut bytes, meter)?;
            Needle::Str(bytes)
        }
        MatchValue::Obj(_) | MatchValue::Arr(_) => return Ok(None),
    }))
}

fn scalar_eq(
    value: MatchValue<'_>,
    needle: &Needle,
    meter: &mut EntryMeter,
) -> Result<bool, EvalError> {
    Ok(match (value, needle) {
        (MatchValue::Null, Needle::Null) => true,
        (MatchValue::Bool(a), Needle::Bool(b)) => a == *b,
        (MatchValue::I64(a), Needle::I64(b)) => a == *b,
        // Mixed-width numbers compare numerically (`1` matches `1.0`)
        // (ADR-0042 D3).
        (MatchValue::I64(a), Needle::F64(b)) => a as f64 == *b,
        (MatchValue::F64(a), Needle::I64(b)) => a == *b as f64,
        (MatchValue::F64(a), Needle::F64(b)) => a == *b,
        (MatchValue::Str(s), Needle::Str(b)) => return s.eq(b, meter),
        _ => false,
    })
}

fn arr_index(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    mut reply: JsonReply<'_, '_>,
) -> Settled {
    let needle = match parse_scalar_needle(argv.arg(3), reply.meter()) {
        Ok(Some(needle)) => needle,
        Ok(None) => return reply.decline(ReplyError::Line("ERR value is not a scalar")),
        Err(error) => return reply.decline(ReplyError::Eval(error)),
    };
    let mut range = [0i64, 0i64];
    for (slot, i) in range.iter_mut().zip(4..argv.len()) {
        let Ok(parsed) = parse_i64(argv.arg(i)) else {
            return reply.decline(ReplyError::Line("ERR value is not an integer or out of range"));
        };
        *slot = parsed;
    }
    let search = ArraySearch { needle: &needle, start: range[0], stop: range[1] };
    let built = arr_index_build(argv, store, cx, now, &mut reply, &search);
    reply.settle(built)
}

/// One `ARRINDEX` query: the needle and its `[start, stop)` window.
struct ArraySearch<'n> {
    needle: &'n Needle,
    start: i64,
    stop: i64,
}

fn arr_index_build<'a>(
    argv: &'a (impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: &mut JsonReply<'_, '_>,
    search: &ArraySearch<'_>,
) -> ReplyBuild<'a> {
    let (key, path) = (argv.arg(1), argv.arg(2));
    let mut program = compile(store, cx, path)?;
    let limits = eval_limits(store);
    let Some(read) = read_doc(store, key, now)? else {
        return Ok(reply.null()?);
    };
    let evaluation = program.eval(read.root, &limits, reply.meter())?;
    let values = evaluation.values();
    if program.is_legacy() {
        let Some(first) = values.first() else {
            return Err(ReplyError::PathMissing(path).into());
        };
        let MatchValue::Arr(array) = first else {
            return Err(ReplyError::NotContaining { path, noun: "an array" }.into());
        };
        let found = array_search(array, search, reply.meter())?;
        return Ok(reply.int(found)?);
    }
    reply.array_header(values.len())?;
    for value in values {
        match value {
            MatchValue::Arr(array) => {
                let found = array_search(array, search, reply.meter())?;
                reply.int(found)?;
            }
            MatchValue::Null
            | MatchValue::Bool(_)
            | MatchValue::I64(_)
            | MatchValue::F64(_)
            | MatchValue::Str(_)
            | MatchValue::Obj(_) => reply.null()?,
        }
    }
    Ok(())
}

/// First element in `[start, stop)` equal to the needle, or −1. `stop ==
/// 0` means end-of-array; negatives resolve from the end; both clamp
/// (ADR-0042 D3).
fn array_search(
    array: &MatchArr<'_>,
    search: &ArraySearch<'_>,
    meter: &mut EntryMeter,
) -> Result<i64, EvalError> {
    let len = count_int(array.len(meter)?);
    let resolve_end = |i: i64| if i < 0 { i + len } else { i };
    let first = resolve_end(search.start).clamp(0, len);
    let last = if search.stop == 0 { len } else { resolve_end(search.stop).clamp(0, len) };
    let mut elements = array.elements();
    let mut at: i64 = 0;
    while at < last
        && let Some(element) = elements.next(meter)?
    {
        if at >= first && scalar_eq(element, search.needle, meter)? {
            return Ok(at);
        }
        at += 1;
    }
    Ok(-1)
}

// ---- object ops + MERGE (M3-S14, ADR-0042 D5/D6) ------------------------------

fn obj_len(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    int_read(argv, store, cx, now, reply, "an object", |value, meter| match value {
        MatchValue::Obj(object) => Ok(Some(object.len(meter)?)),
        MatchValue::Null
        | MatchValue::Bool(_)
        | MatchValue::I64(_)
        | MatchValue::F64(_)
        | MatchValue::Str(_)
        | MatchValue::Arr(_) => Ok(None),
    })
}

fn obj_keys(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    mut reply: JsonReply<'_, '_>,
) -> Settled {
    let built = obj_keys_build(argv, store, cx, now, &mut reply);
    reply.settle(built)
}

/// Every key of every match, each charged as it is written (ADR-0099 A1):
/// duplicate union members repeat a match up to `max_matches` times.
fn obj_keys_build<'a>(
    argv: &'a (impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: &mut JsonReply<'_, '_>,
) -> ReplyBuild<'a> {
    let path: &[u8] = if argv.len() > 2 { argv.arg(2) } else { b"." };
    let mut program = compile(store, cx, path)?;
    let limits = eval_limits(store);
    let Some(read) = read_doc(store, argv.arg(1), now)? else {
        return Ok(reply.null()?);
    };
    let evaluation = program.eval(read.root, &limits, reply.meter())?;
    let values = evaluation.values();
    if program.is_legacy() {
        let Some(first) = values.first() else {
            return Err(ReplyError::PathMissing(path).into());
        };
        let MatchValue::Obj(object) = first else {
            return Err(ReplyError::NotContaining { path, noun: "an object" }.into());
        };
        return write_keys(object, reply);
    }
    reply.array_header(values.len())?;
    for value in values {
        match value {
            MatchValue::Obj(object) => write_keys(object, reply)?,
            MatchValue::Null
            | MatchValue::Bool(_)
            | MatchValue::I64(_)
            | MatchValue::F64(_)
            | MatchValue::Str(_)
            | MatchValue::Arr(_) => reply.null()?,
        }
    }
    Ok(())
}

/// One object's keys, in insertion order — the only order the format has
/// (ADR-0036).
fn write_keys(object: &MatchObj<'_>, reply: &mut JsonReply<'_, '_>) -> ReplyBuild<'static> {
    let count = object.len(reply.meter())?;
    reply.array_header(usize::try_from(count).unwrap_or(usize::MAX))?;
    let mut entries = object.entries();
    while let Some((key, _)) = entries.next(reply.meter())? {
        reply.text(&key)?;
    }
    Ok(())
}

fn merge(
    argv: &(impl Argv + ?Sized),
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    now: Nanos,
    reply: JsonReply<'_, '_>,
) -> Settled {
    let (key, path) = (argv.arg(1), argv.arg(2));
    let program = match compile(store, cx, path) {
        Ok(program) => program,
        Err(error) => return reply.decline(error),
    };
    let mut buf = cx.node.json_ingest_buf.take();
    let settled = match parse_value(store, cx, argv.arg(3), &mut buf) {
        Ok(idoc) => merge_parsed(reply, store, key, path, program, &idoc, cx, now),
        Err(error) => reply.decline(error),
    };
    cx.node.json_ingest_buf.replace(buf);
    settled
}

/// The post-parse half of `JSON.MERGE` (ADR-0042 D6): existing matches
/// merge in place; a missing key creates at the root only; an existing
/// key with no matches follows the SET parent-creation rule with the
/// null-stripped patch.
#[allow(clippy::too_many_arguments)]
fn merge_parsed(
    mut reply: JsonReply<'_, '_>,
    store: &mut StoreMut<'_>,
    key: &[u8],
    path: &[u8],
    mut program: JsonPath,
    idoc: &CanonicalDoc<'_>,
    cx: &ConnCx,
    now: Nanos,
) -> Settled {
    let fragment = idoc.body();
    if program.is_root() && store.json_get(key, now).ok().flatten().is_none() {
        // Missing key, root path: create with MergePatch(absent, patch).
        // Wrong types surface through json_set's guard.
        return merge_create(reply, store, key, fragment, cx, now);
    }
    let frozen = match frozen_doc(store, key, now, CREATE_AT_ROOT) {
        Ok(frozen) => frozen,
        Err(error) => return reply.decline(error),
    };
    let doc = TapeDoc::from_validated_bytes(&frozen);
    let target = MergeTarget { key, path, doc: &doc };
    let limits = eval_limits(store);
    let matches = match program.eval(doc.root(), &limits, reply.meter()) {
        Ok(matches) => matches,
        Err(error) => return reply.decline(error.into()),
    };
    if !matches.is_empty() {
        let op = ApplyOp::Merge { patch: fragment };
        return merge_apply(reply, store, &target, &mut program, &op, cx, now);
    }
    // The SET parent-creation rule (ADR-0041 D6), with the merged-against-
    // absent value (nulls stripped through object chains); the parent is a
    // cut of the compiled path.
    let Some((mut parent, name)) = program.into_parent() else {
        return reply.decline(ReplyError::PathMissing(path));
    };
    let created = inf_doc::merge_absent_document(fragment);
    let op = ApplyOp::SetMember { key: &name, fragment: created.body() };
    merge_apply(reply, store, &target, &mut parent, &op, cx, now)
}

/// `MERGE`'s root create is a post-image whose reply is known only after
/// the store call: the `Status` shape is reserved first.
fn merge_create(
    reply: JsonReply<'_, '_>,
    store: &mut StoreMut<'_>,
    key: &[u8],
    fragment: &[u8],
    cx: &ConnCx,
    now: Nanos,
) -> Settled {
    let created = inf_doc::merge_absent_document(fragment);
    let fixed = match reply.reserve_fixed(FixedShape::Status) {
        FixedReservation::Reserved(fixed) => fixed,
        FixedReservation::Refused(settled) => return settled,
    };
    if let Err(error) = durable_full_fits(cx, key, created.as_bytes()) {
        return fixed.decline(error);
    }
    let opts = JsonSetOptions { cond: SetCond::Always, expire: SetExpire::Keep };
    match store.json_set(key, &created, opts, now) {
        Ok(JsonSetOutcome::Applied) => {
            capture_full(cx);
            fixed.write(FixedValue::Ok)
        }
        Ok(JsonSetOutcome::Skipped) => unreachable!("unconditional set applies"),
        Ok(JsonSetOutcome::Removed) => {
            capture_delete(cx);
            fixed.write(FixedValue::Ok)
        }
        Err(error) => fixed.decline(ReplyError::Op(error)),
    }
}

/// A path `JSON.MERGE` over an existing document.
struct MergeTarget<'t> {
    key: &'t [u8],
    path: &'t [u8],
    doc: &'t TapeDoc<'t>,
}

/// Run one merge-family apply + commit; a no-op merge (byte-equal
/// output, ADR-0041 D8) is still `+OK`.
fn merge_apply(
    mut reply: JsonReply<'_, '_>,
    store: &mut StoreMut<'_>,
    target: &MergeTarget<'_>,
    program: &mut JsonPath,
    op: &ApplyOp<'_>,
    cx: &ConnCx,
    now: Nanos,
) -> Settled {
    let limits = eval_limits(store);
    match program.apply(target.doc, op, &limits, store.doc_limits(), reply.meter()) {
        Ok(outcome) => {
            if matches!(op, ApplyOp::SetMember { .. }) && outcome.document.is_none() {
                // Zero eligible parents: the oracle's path error arm.
                return reply.decline(ReplyError::PathMissing(target.path));
            }
            let edit = PathEdit { key: target.key, log: program.log(), op, outcome: &outcome };
            commit_delta(reply, &edit, store, cx, now, |reply| Ok(reply.ok()?))
        }
        Err(error) => reply.decline(error.into()),
    }
}

/// Parse the trailing value arguments and wrap them as the single
/// ADR-0042 D2 canonical array operand. Its refusals — an element that
/// nests `DEPTH_MAX`, an operand past the size ceiling — answer through the
/// apply error texts, ahead of path compile and key lookup (ADR-0169 D3).
fn parse_array_operand(
    store: &CellStore,
    cx: &ConnCx,
    argv: &(impl Argv + ?Sized),
    first_value: usize,
) -> Result<Vec<u8>, ReplyError<'static>> {
    let mut docs: Vec<Vec<u8>> = Vec::with_capacity(argv.len() - first_value);
    for i in first_value..argv.len() {
        let mut out = Vec::new();
        parse_value(store, cx, argv.arg(i), &mut out)?;
        docs.push(out);
    }
    let fragments: Vec<&[u8]> = docs.iter().map(|d| &d[inf_doc::HEADER_LEN..]).collect();
    inf_doc::array_operand(&fragments).map_err(ReplyError::Apply)
}

/// The shared mutation prologue: compile, freeze, apply. Returns the
/// compiled program too — reply shaping branches on its recorded mode
/// (ADR-0217 D2: mode lives on the program, never re-derived from text).
fn mutate(
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    key: &[u8],
    path: &[u8],
    op: &ApplyOp<'_>,
    now: Nanos,
    meter: &mut EntryMeter,
) -> Result<(JsonPath, ApplyOutcome), ReplyError<'static>> {
    let mut program = compile(store, cx, path)?;
    let outcome = mutate_with(store, key, &mut program, op, now, meter)?;
    Ok((program, outcome))
}

/// Canonical fallback for callers that already compiled the program (the
/// scalar probe's `Unsupported` arm). One freeze/apply/error mapping path
/// keeps fast-path fallback behavior identical to ordinary mutations.
fn mutate_with(
    store: &mut StoreMut<'_>,
    key: &[u8],
    program: &mut JsonPath,
    op: &ApplyOp<'_>,
    now: Nanos,
    meter: &mut EntryMeter,
) -> Result<ApplyOutcome, ReplyError<'static>> {
    let frozen = frozen_doc(store, key, now, MISSING_KEY)?;
    let doc = TapeDoc::from_validated_bytes(&frozen);
    let limits = eval_limits(store);
    Ok(program.apply(&doc, op, &limits, store.doc_limits(), meter)?)
}

/// How a counting mutation (`STRAPPEND`, `ARRAPPEND`, `ARRINSERT`,
/// `ARRTRIM`) reads one match's result, and the noun of its type error.
#[derive(Copy, Clone)]
struct PerMatchCount {
    noun: &'static str,
    project: fn(&MatchResult) -> Option<i64>,
}

/// Plan a counting mutation and commit it with its per-match reply.
#[allow(clippy::too_many_arguments)]
fn mutate_counting(
    mut reply: JsonReply<'_, '_>,
    store: &mut StoreMut<'_>,
    cx: &ConnCx,
    key: &[u8],
    path: &[u8],
    op: &ApplyOp<'_>,
    now: Nanos,
    count: PerMatchCount,
) -> Settled {
    let (program, outcome) = match mutate(store, cx, key, path, op, now, reply.meter()) {
        Ok(planned) => planned,
        Err(error) => return reply.decline(error),
    };
    let legacy = program.is_legacy();
    let edit = PathEdit { key, log: program.log(), op, outcome: &outcome };
    commit_delta(reply, &edit, store, cx, now, |reply| {
        int_per_match(reply, path, legacy, &outcome.results, count)
    })
}

/// `$`-mode per-match integer array or the legacy last-match integer;
/// skipped matches answer nulls / the pinned `does not contain a {noun}`
/// type error.
fn int_per_match<'a>(
    reply: &mut JsonReply<'_, '_>,
    path: &'a [u8],
    legacy: bool,
    results: &[MatchResult],
    count: PerMatchCount,
) -> ReplyBuild<'a> {
    if legacy {
        return match last_applied(results).as_ref().and_then(count.project) {
            Some(n) => Ok(reply.int(n)?),
            None if results.is_empty() => Err(ReplyError::PathMissing(path).into()),
            None => Err(ReplyError::NotContaining { path, noun: count.noun }.into()),
        };
    }
    reply.array_header(results.len())?;
    for result in results {
        match (count.project)(result) {
            Some(n) => reply.int(n)?,
            None => reply.null()?,
        }
    }
    Ok(())
}

// ---- reply-shape matrix source (M3-S15, ADR-0042 D8) ---------------------------

/// One row of the generated `docs/json-reply-shapes.md` (§3.2: the
/// reply-shape matrix is a frozen, generated artifact — the compat
/// crate renders this table and its staleness test gates CI). The table
/// lives beside the handlers it describes so a shape change and its
/// declaration change in one diff. S21 byte-diffs this surface under both
/// protocols and publishes every accepted divergence in the compat matrix.
pub struct ReplyShape {
    pub name: &'static str,
    /// Carries `CmdFlags::WRITE` (the ADR-0041 D4 durable guard set).
    pub write: bool,
    /// Reply under a `$`-mode path.
    pub dollar: &'static str,
    /// Reply under a legacy path (first match for reads, last applied
    /// match for mutations — ADR-0041 D7).
    pub legacy: &'static str,
    /// RESP3 delta over RESP2, pinned to the RedisJSON oracle.
    pub resp3: &'static str,
    pub notes: &'static str,
}

const NULLS: &str = "nulls are `_` instead of `$-1`";

/// The declared shape matrix, one row per `JSON.*` registry command
/// (enforced 1:1 by the compat renderer).
pub static JSON_REPLY_SHAPES: &[ReplyShape] = &[
    ReplyShape {
        name: "JSON.SET",
        write: true,
        dollar: "`+OK`; null when NX/XX skips",
        legacy: "same as `$` mode",
        resp3: NULLS,
        notes: "a missing key takes a root path only (another path answers `-ERR new objects \
                must be created at the root`); with no match, only a final child name creates, \
                in every matched object parent (others skipped; ADR-0041 D6); root sets \
                preserve TTL",
    },
    ReplyShape {
        name: "JSON.GET",
        write: false,
        dollar: "bulk JSON text: array of matches; multi-path wraps an object keyed by the \
                 path strings as given",
        legacy: "bulk JSON text: first match, unwrapped; zero matches error",
        resp3: NULLS,
        notes: "`INDENT`/`NEWLINE`/`SPACE` honored; missing key is null in both modes",
    },
    ReplyShape {
        name: "JSON.MGET",
        write: false,
        dollar: "array: per key, bulk JSON match-array or null",
        legacy: "array: per key, bulk first match or null",
        resp3: NULLS,
        notes: "per-key atomicity only — no cross-cell snapshot (ADR-0041 D9); one entry limit \
                on each cell its keys lie on, so whether it is refused depends on how they spread \
                (ADR-0217 D13); a reply over `doc-max-reply-bytes`, counted over the whole array, \
                answers `ERR reply too large` and no element is served (ADR-0173 D1)",
    },
    ReplyShape {
        name: "JSON.DEL",
        write: true,
        dollar: "integer: matches removed",
        legacy: "integer: matches removed",
        resp3: "identical",
        notes: "root path deletes the key (kernel-owned lifecycle)",
    },
    ReplyShape {
        name: "JSON.FORGET",
        write: true,
        dollar: "integer: matches removed",
        legacy: "integer: matches removed",
        resp3: "identical",
        notes: "alias of JSON.DEL",
    },
    ReplyShape {
        name: "JSON.TYPE",
        write: false,
        dollar: "array of type-name bulk strings",
        legacy: "bulk string: first match's type; null when the path misses",
        resp3: "`$` mode: array of one-element bulk-string arrays; legacy: one-element array \
                containing the bulk string or null",
        notes: "`integer` and `number` are distinct names (RedisJSON parity)",
    },
    ReplyShape {
        name: "JSON.NUMINCRBY",
        write: true,
        dollar: "bulk JSON text array: new value per match, null for non-numbers",
        legacy: "bulk JSON text: last applied match's new value",
        resp3: "native integer/double/null array in both modes; legacy has one element",
        notes: "i64 overflow / non-finite results abort the whole command",
    },
    ReplyShape {
        name: "JSON.NUMMULTBY",
        write: true,
        dollar: "bulk JSON text array: new value per match, null for non-numbers",
        legacy: "bulk JSON text: last applied match's new value",
        resp3: "native integer/double/null array in both modes; legacy has one element",
        notes: "same numeric model as NUMINCRBY",
    },
    ReplyShape {
        name: "JSON.STRAPPEND",
        write: true,
        dollar: "array: new byte length per match, null for non-strings",
        legacy: "integer: last applied match's new length",
        resp3: NULLS,
        notes: "operand must be a JSON string; the no-path form appends at the legacy root",
    },
    ReplyShape {
        name: "JSON.STRLEN",
        write: false,
        dollar: "array: byte length per match, null for non-strings",
        legacy: "integer: first match's length",
        resp3: NULLS,
        notes: "missing key is null",
    },
    ReplyShape {
        name: "JSON.TOGGLE",
        write: true,
        dollar: "array: 0/1 per match, null for non-booleans",
        legacy: "bulk `true`/`false`: last applied match's new value",
        resp3: NULLS,
        notes: "booleans only; others skip",
    },
    ReplyShape {
        name: "JSON.CLEAR",
        write: true,
        dollar: "integer: values cleared",
        legacy: "integer: values cleared",
        resp3: "identical",
        notes: "already-empty containers and zero numbers skip, uncounted (ADR-0041 D8)",
    },
    ReplyShape {
        name: "JSON.ARRAPPEND",
        write: true,
        dollar: "array: new length per match, null for non-arrays",
        legacy: "integer: last applied match's new length",
        resp3: NULLS,
        notes: "three-argument form appends one value at the legacy root (ADR-0042 D7)",
    },
    ReplyShape {
        name: "JSON.ARRINSERT",
        write: true,
        dollar: "array: new length per match, null for non-arrays",
        legacy: "integer: last applied match's new length",
        resp3: NULLS,
        notes: "resolved index outside `0..=len` aborts the whole command (ADR-0042 D3)",
    },
    ReplyShape {
        name: "JSON.ARRINDEX",
        write: false,
        dollar: "array: found index or -1 per match, null for non-arrays",
        legacy: "integer: first match's found index or -1",
        resp3: NULLS,
        notes: "scalar needles only; `[start, stop)` with `stop == 0` meaning end",
    },
    ReplyShape {
        name: "JSON.ARRLEN",
        write: false,
        dollar: "array: length per match, null for non-arrays",
        legacy: "integer: first match's length",
        resp3: NULLS,
        notes: "missing key is null",
    },
    ReplyShape {
        name: "JSON.ARRPOP",
        write: true,
        dollar: "array: popped element as bulk JSON text per match, null for non-arrays \
                 and empty arrays",
        legacy: "bulk JSON text: last array match's popped element; null when it was empty",
        resp3: NULLS,
        notes: "index defaults to -1; out-of-range clamps to the nearest end (ADR-0042 D3); a \
                reply over `doc-max-reply-bytes` answers `ERR reply too large` and nothing is \
                popped",
    },
    ReplyShape {
        name: "JSON.ARRTRIM",
        write: true,
        dollar: "array: new length per match, null for non-arrays",
        legacy: "integer: last applied match's new length",
        resp3: NULLS,
        notes: "inclusive window; out-of-range clamps, never errors (ADR-0042 D3)",
    },
    ReplyShape {
        name: "JSON.OBJKEYS",
        write: false,
        dollar: "array: per match, array of key bulk strings or null for non-objects",
        legacy: "array of key bulk strings: first match",
        resp3: NULLS,
        notes: "keys in insertion order (ADR-0036); a reply over `doc-max-reply-bytes` \
                answers `ERR reply too large`",
    },
    ReplyShape {
        name: "JSON.OBJLEN",
        write: false,
        dollar: "array: entry count per match, null for non-objects",
        legacy: "integer: first match's entry count",
        resp3: NULLS,
        notes: "missing key is null",
    },
    ReplyShape {
        name: "JSON.MERGE",
        write: true,
        dollar: "`+OK`",
        legacy: "`+OK`",
        resp3: "identical",
        notes: "RFC 7386 at the selected value; null members inside object patches delete \
                keys (ADR-0042 D6); creates missing keys at the root",
    },
    ReplyShape {
        name: "JSON.DEBUG",
        write: false,
        dollar: "integer: exact attributed bytes for `MEMORY key`; missing key is null",
        legacy: "same (the command has no path mode)",
        resp3: NULLS,
        notes: "partial: shared pools and allocator slack remain in INFO memory, not per key",
    },
];

/// Each `JSON.*` command's own charge over one document and path, the
/// table both legs of the namespace limit's falsifier read.
#[cfg(test)]
#[path = "../tests/support/path_limit_charges.rs"]
pub(crate) mod path_limit_charges;

#[cfg(test)]
mod tests {
    use super::*;
    use inf_wire::Protocol;

    /// The form is a value of the parse: no path or exactly the one path
    /// `.` is `Whole`; one `$` path or path below the root is `Path`, and
    /// several paths, the root's twice included, are `Paths`.
    #[test]
    fn get_form_is_whole_for_no_path_or_the_one_root_path() {
        let form = |argv: &[&[u8]]| match parse_get_args(argv) {
            Ok(GetArgs { form: GetForm::Whole, .. }) => "whole",
            Ok(GetArgs { form: GetForm::Path(_), .. }) => "path",
            Ok(GetArgs { form: GetForm::Paths(_), .. }) => "paths",
            Err(_) => "refused",
        };
        assert_eq!(form(&[b"JSON.GET", b"k"]), "whole");
        assert_eq!(form(&[b"JSON.GET", b"k", b"."]), "whole");
        assert_eq!(form(&[b"JSON.GET", b"k", b"INDENT", b"  ", b"NOESCAPE", b"."]), "whole");
        assert_eq!(form(&[b"JSON.GET", b"k", b"$"]), "path");
        assert_eq!(form(&[b"JSON.GET", b"k", b".a"]), "path");
        assert_eq!(form(&[b"JSON.GET", b"k", b".", b"."]), "paths");
        assert_eq!(form(&[b"JSON.GET", b"k", b"INDENT"]), "refused");
    }

    /// Format options a stream would keep past one maximum value are
    /// refused before the store is read; at the bound they are not.
    #[test]
    fn get_format_options_past_one_value_are_refused() {
        let at = vec![b' '; GET_FORMAT_OPTIONS_BYTES_MAX - 2];
        let argv: [&[u8]; 8] =
            [b"JSON.GET", b"k", b"INDENT", &at, b"NEWLINE", b"\n", b"SPACE", b" "];
        assert!(parse_get_args(&argv[..]).is_ok(), "at the bound");
        let argv: [&[u8]; 8] =
            [b"JSON.GET", b"k", b"INDENT", &at, b"NEWLINE", b"\n", b"SPACE", b"  "];
        match parse_get_args(&argv[..]) {
            Err(ReplyError::Line(line)) => assert_eq!(line, REPLY_TOO_LARGE),
            Ok(_) | Err(_) => panic!("one byte past the bound is refused"),
        }
    }

    fn durable_cx(budget: usize, record_max: usize) -> ConnCx {
        let cx = ConnCx {
            ns: crate::exec::ConnNamespace::Named(inf_store::NsId(16)),
            ..ConnCx::try_default().expect("fixture cache allocation")
        };
        cx.node.doc_log_admission.set(Some(DocLogAdmission {
            budget,
            record_max,
            late: false,
            passed: 0,
            refused: false,
        }));
        cx
    }

    #[test]
    fn exact_full_image_admission_refuses_before_root_commit() {
        let argv: [&[u8]; 4] = [b"JSON.SET", b"doc", b"$", br#"{"pad":"xxxxxxxx"}"#];
        let now = Nanos::from_millis(1);
        for (budget, record_max, prefix) in [
            (1, usize::MAX, b"-BUSY".as_slice()),
            (usize::MAX, 1, b"-ERR document too large".as_slice()),
        ] {
            let mut keyspace_store = inf_store::Keyspace::new(
                Default::default(),
                &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
            );
            let mut store = keyspace_store.db_mut(0);
            let cx = durable_cx(budget, record_max);
            let mut out = inf_wire::ReplyStream::new(Vec::new());
            {
                let mut writer = RespWriter::new(out.open(), Protocol::Resp2);
                execute_json(CommandId::JsonSet, &argv[..], &mut store, &cx, now, &mut writer);
            }
            let out = out.into_vec();
            assert!(out.starts_with(prefix), "reply was {}", String::from_utf8_lossy(&out));
            assert!(store.json_freeze(b"doc", now).unwrap().is_none(), "refusal committed state");
            // The BUSY refusal is the only one the `log_admission_busy`
            // gauge counts — a too-large record is a caller error, not
            // staging pressure (v0.4.0-alpha instrument fix).
            let busy = u64::from(prefix.starts_with(b"-BUSY"));
            assert_eq!(cx.node.log_admission_busy.get(), busy, "refusal counter");
        }
    }

    fn run(argv: &[&[u8]], store: &mut StoreMut<'_>, cx: &ConnCx, now: Nanos) -> Vec<u8> {
        let meta = inf_wire::lookup(argv[0]).expect("a registered JSON command");
        let mut out = inf_wire::ReplyStream::new(Vec::new());
        {
            let mut writer = RespWriter::new(out.open(), Protocol::Resp2);
            execute_json(meta.id, argv, store, cx, now, &mut writer);
        }
        out.into_vec()
    }

    /// `[[["y"×40000]]]`, written through the handler under an unbounded
    /// staging admission, with the doc-log scratch cleared afterwards.
    fn pop_store(budget: usize) -> (inf_store::Keyspace, Vec<u8>) {
        let config = inf_store::StoreConfig { doc_max_reply_bytes: budget, ..Default::default() };
        let mut keyspace_store = inf_store::Keyspace::new(
            config,
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );

        let cx = durable_cx(usize::MAX, usize::MAX);
        let element = format!("\"{}\"", "y".repeat(40_000));
        let doc = format!("[[[{element}]]]");
        let now = Nanos::from_millis(1);
        let reply = run(
            &[b"JSON.SET", b"p", b"$", doc.as_bytes()],
            &mut keyspace_store.db_mut(0),
            &cx,
            now,
        );
        assert_eq!(reply, b"+OK\r\n");
        (keyspace_store, element.into_bytes())
    }

    /// ADR-0099 A1 (R2, R5): a refused path mutation leaves no reply byte,
    /// no store write and no doc-log capture. Four raw matches of one
    /// 40 KB element are 160,052 reply bytes against a 64 KiB budget.
    #[test]
    fn refused_reply_leaves_the_document_and_the_doc_log_untouched() {
        let (mut keyspace, _) = pop_store(64 << 10);
        let mut store = keyspace.db_mut(0);
        let cx = durable_cx(usize::MAX, usize::MAX);
        let now = Nanos::from_millis(2);
        let before = store.json_freeze(b"p", now).unwrap().expect("fixture document");
        let reply = run(&[b"JSON.ARRPOP", b"p", b"$[0,0][0,0]"], &mut store, &cx, now);
        let shown = String::from_utf8_lossy(&reply[..reply.len().min(48)]).into_owned();
        assert!(reply == b"-ERR reply too large\r\n", "reply {} B: {shown:?}", reply.len());
        let after = store.json_freeze(b"p", now).unwrap().expect("fixture document");
        assert!(after == before, "the refused pop changed the document");
        let intent = &cx.node.doc_log.borrow().intent;
        assert!(matches!(intent, DocLogIntent::None), "doc-log intent {intent:?}");
    }

    /// ADR-0099 A1's transition table, row `Built` × `Refused(err)`: the
    /// reply is built before the commit, so a staging refusal rolls the
    /// built frame back and answers exactly its own error line.
    #[test]
    fn commit_refusal_replaces_the_built_reply() {
        let (mut keyspace, _) = pop_store(inf_store::StoreConfig::default().doc_max_reply_bytes);
        let mut store = keyspace.db_mut(0);
        let cx = durable_cx(1, usize::MAX);
        let now = Nanos::from_millis(2);
        let reply = run(&[b"JSON.ARRPOP", b"p", b"$[0][0]"], &mut store, &cx, now);
        let want = format!("-{}\r\n", crate::durable::STAGING_BUSY_ERROR);
        assert_eq!(String::from_utf8_lossy(&reply), want);
        assert_eq!(cx.node.log_admission_busy.get(), 1, "the refusal is the staging one");
    }

    use super::path_limit_charges as charges;

    /// A keyspace holding `document` under the table's key in named
    /// namespaces 16 onward, one at each limit of `limits` (`None`: the key
    /// absent), the doc log cleared.
    fn limited_stores(limits: &[Option<u64>], document: &str) -> (inf_store::Keyspace, ConnCx) {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        let mut keyspace = inf_store::Keyspace::new(Default::default(), &census);
        let cx = durable_cx(usize::MAX, usize::MAX);
        for (at, limit) in limits.iter().enumerate() {
            let id = 16 + u32::try_from(at).expect("few stores");
            let spec = inf_store::NsSpec {
                id: inf_store::NsId(id),
                name: format!("ns{id}").into_bytes(),
                mode: inf_store::NsMode::Memory,
                fsync: None,
                policy: None,
                maxmemory: None,
                tier: None,
                path_entries_max: limit.map(|v| inf_store::PathEntriesMax::new(v).expect("v")),
            };
            keyspace.ns_create(spec, &census).expect("a namespace");
            let mut store = keyspace.ns_store_mut(inf_store::NsId(id)).expect("materialized");
            let argv: [&[u8]; 4] = [b"JSON.SET", b"d", b"$", document.as_bytes()];
            assert_eq!(run(&argv, &mut store, &cx, Nanos::from_millis(1)), b"+OK\r\n");
        }
        cx.node.doc_log.borrow_mut().clear();
        (keyspace, cx)
    }

    const SPENT: &[u8] = b"-ERR path examined too many entries\r\n";

    /// ADR-0244 D1 at the store tier: every `JSON.*` command of the registry
    /// whose key is its first argument (all but `JSON.DEBUG`, which reads no
    /// path) has one row. Through the one start, a store at the row's V
    /// answers what one with no limit answers, and one at V − 1 answers the
    /// meter's error, counts one refused walk, and writes and logs nothing:
    /// V is the command's own charge, the least limit it answers at, since
    /// the meter refuses exactly a charge past its limit.
    #[test]
    fn a_namespace_limit_bounds_every_json_command_at_its_own_charge() {
        let rows = charges::S48_CHARGES;
        let family: Vec<&str> = inf_wire::COMMANDS
            .iter()
            .filter(|meta| meta.keys.first == 1)
            .map(|meta| meta.name)
            .filter(|name| name.starts_with("JSON."))
            .collect();
        for name in &family {
            let count = rows.iter().filter(|row| row.command == *name).count();
            assert_eq!(count, 1, "{name}: one row of S48_CHARGES");
        }
        assert_eq!(rows.len(), family.len(), "no row names a command outside the family");
        for row in rows {
            assert!(row.entries >= 2, "{}: V - 1 must be a limit", row.command);
            a_row_answers_at_its_charge(row);
        }
    }

    fn a_row_answers_at_its_charge(row: &charges::Charge) {
        let argv: Vec<&[u8]> = row.argv().into_iter().map(str::as_bytes).collect();
        let v = row.entries;
        let chain = charges::chain(charges::CHAIN_DEPTH);
        let (mut keyspace, cx) = limited_stores(&[None, Some(v), Some(v - 1)], &chain);
        let now = Nanos::from_millis(3);
        let mut answers = Vec::new();
        for id in [16, 17, 18] {
            let mut store = keyspace.ns_store_mut(inf_store::NsId(id)).expect("store");
            let before = store.json_freeze(b"d", now).unwrap().expect("the chain");
            let refused = cx.node.json_path_walks_refused_cell.get();
            answers.push(run(&argv, &mut store, &cx, now));
            let counted = cx.node.json_path_walks_refused_cell.get() - refused;
            let what = format!("{}: a refusal iff at V - 1, ns {id}", row.command);
            assert_eq!(counted, u64::from(id == 18), "{what}");
            let after = store.json_freeze(b"d", now).unwrap().expect("the chain");
            assert!(after == before, "{}: the document changed at ns {id}", row.command);
            let intent = &cx.node.doc_log.borrow().intent;
            assert!(matches!(intent, DocLogIntent::None), "{}: logged {intent:?}", row.command);
        }
        let shown =
            |reply: &[u8]| String::from_utf8_lossy(&reply[..reply.len().min(64)]).into_owned();
        assert_eq!(answers[1], answers[0], "{} at V: {}", row.command, shown(&answers[1]));
        assert_ne!(answers[0], SPENT, "{}: the ceiling answers", row.command);
        assert_eq!(answers[2], SPENT, "{} at V - 1: {}", row.command, shown(&answers[2]));
    }

    /// ADR-0246 F2 at the store tier: every path-taking `JSON.*` command has
    /// one filter row. At v = V it answers as with no limit; at V − 1 it
    /// answers the meter's error, counts one refused walk, and writes and
    /// logs nothing. A test's fuel is on the meter, so a walk that drops it
    /// (the `inf_canary_filter_uncharged` plant) answers at V − 1, red.
    #[test]
    fn a_filter_row_answers_at_its_own_charge() {
        let rows = charges::FILTER_CHARGES;
        let family: Vec<&str> = inf_wire::COMMANDS
            .iter()
            .filter(|meta| meta.keys.first == 1 && meta.name.starts_with("JSON."))
            .map(|meta| meta.name)
            .collect();
        for name in &family {
            let count = rows.iter().filter(|row| row.command == *name).count();
            assert_eq!(count, 1, "{name}: one row of FILTER_CHARGES");
        }
        assert_eq!(rows.len(), family.len(), "no row names a command outside the family");
        for row in rows {
            let argv: Vec<&[u8]> = row.argv().into_iter().map(str::as_bytes).collect();
            let v = row.entries;
            assert!(v >= 2, "{}: V - 1 must be a limit", row.command);
            let document = charges::FILTER_DOCUMENT;
            let (mut keyspace, cx) = limited_stores(&[None, Some(v), Some(v - 1)], document);
            let now = Nanos::from_millis(3);
            let mut answers = Vec::new();
            for id in [16, 17, 18] {
                let mut store = keyspace.ns_store_mut(inf_store::NsId(id)).expect("store");
                let before = store.json_freeze(b"d", now).unwrap().expect("the document");
                let refused = cx.node.json_path_walks_refused_cell.get();
                answers.push(run(&argv, &mut store, &cx, now));
                let counted = cx.node.json_path_walks_refused_cell.get() - refused;
                assert_eq!(counted, u64::from(id == 18), "{}: ns {id}", row.command);
                let after = store.json_freeze(b"d", now).unwrap().expect("the document");
                assert!(after == before, "{}: the document changed at ns {id}", row.command);
                let intent = &cx.node.doc_log.borrow().intent;
                assert!(matches!(intent, DocLogIntent::None), "{}: logged {intent:?}", row.command);
            }
            let shown = String::from_utf8_lossy(&answers[1]).into_owned();
            assert_eq!(answers[1], answers[0], "{} at V: {shown}", row.command);
            assert_ne!(answers[0], SPENT, "{}: the ceiling answers", row.command);
            assert_eq!(answers[2], SPENT, "{} at V - 1", row.command);
        }
    }

    /// ADR-0246 F2's write leg at the store tier: a filter write that changes
    /// the document commits and logs its full image at v = V, and at V − 1
    /// answers the meter's error with the document unchanged and nothing
    /// logged. Both selected elements change at V, so a stop between them
    /// would show as one changed element.
    #[test]
    fn a_committing_filter_write_answers_at_its_own_charge() {
        let row = &charges::FILTER_WRITE;
        let argv = row.argv.map(str::as_bytes);
        let v = row.entries;
        assert!(v >= 2, "V - 1 must be a limit");
        let (mut keyspace, cx) =
            limited_stores(&[None, Some(v), Some(v - 1)], charges::FILTER_DOCUMENT);
        let now = Nanos::from_millis(3);
        let mut written = Vec::new();
        for (id, admitted) in [(16, true), (17, true), (18, false)] {
            let mut store = keyspace.ns_store_mut(inf_store::NsId(id)).expect("store");
            let before = store.json_freeze(b"d", now).unwrap().expect("the document");
            let refused = cx.node.json_path_walks_refused_cell.get();
            let reply = run(&argv, &mut store, &cx, now);
            let shown = String::from_utf8_lossy(&reply).into_owned();
            let want: &[u8] = if admitted { b"+OK\r\n" } else { SPENT };
            assert_eq!(reply, want, "ns {id}: {shown}");
            let counted = cx.node.json_path_walks_refused_cell.get() - refused;
            assert_eq!(counted, u64::from(!admitted), "ns {id}: refusals counted");
            let after = store.json_freeze(b"d", now).unwrap().expect("the document");
            assert_eq!(after != before, admitted, "ns {id}: the document changed");
            {
                let intent = &cx.node.doc_log.borrow().intent;
                match admitted {
                    true => assert!(matches!(intent, DocLogIntent::Full), "ns {id}: {intent:?}"),
                    false => assert!(matches!(intent, DocLogIntent::None), "ns {id}: {intent:?}"),
                }
            }
            cx.node.doc_log.borrow_mut().clear();
            written.push(run(&[b"JSON.GET", b"d", b"$.a[*].p"], &mut store, &cx, now));
        }
        assert_eq!(written[0], b"$7\r\n[0,9,9]\r\n", "both selected elements change");
        assert_eq!(written[1], written[0], "V commits as with no limit");
        assert_eq!(written[2], b"$7\r\n[0,2,3]\r\n", "V - 1 changes no element");
    }

    /// ADR-0246 I4: a write through a filter logs its full image, where the
    /// same edit named plainly logs a delta (the `inf_canary_filter_delta`
    /// plant logs a delta, red).
    #[test]
    fn a_filter_write_logs_its_full_image() {
        let document = r#"{"a":[{"b":1},{"b":5}]}"#;
        let (mut keyspace, cx) = limited_stores(&[None], document);
        let now = Nanos::from_millis(3);
        let mut store = keyspace.ns_store_mut(inf_store::NsId(16)).expect("store");
        for (path, full) in [("$.a[1].c", false), ("$.a[?(@.b>1)].c", true)] {
            let argv: [&[u8]; 4] = [b"JSON.SET", b"d", path.as_bytes(), b"1"];
            assert_eq!(run(&argv, &mut store, &cx, now), b"+OK\r\n", "{path}");
            {
                let intent = &cx.node.doc_log.borrow().intent;
                match full {
                    true => assert!(matches!(intent, DocLogIntent::Full), "{path}: {intent:?}"),
                    false => {
                        assert!(matches!(intent, DocLogIntent::Delta { .. }), "{path}: {intent:?}");
                    }
                }
            }
            cx.node.doc_log.borrow_mut().clear();
        }
    }

    /// ADR-0246 D4: a test past `QL_PREDICATE_FUEL` refuses the
    /// command with INF.QL's text and its own counter, the meter's unmoved;
    /// `JSON.MGET` refuses whole, no element. The `inf_canary_filter_fuel_uncapped`
    /// plant answers it, red.
    #[test]
    fn a_test_past_the_fuel_cap_refuses_the_command() {
        // Past the cap whatever it is: one fuel a node the walk visits, so a
        // test over cap + 2 values spends more than the cap.
        let count = usize::try_from(inf_query::limits::QL_PREDICATE_FUEL).expect("a count") + 2;
        let tags = vec!["0"; count].join(",");
        let document = format!(r#"[{{"t":[{tags}]}}]"#);
        let (mut keyspace, cx) = limited_stores(&[None], &document);
        let now = Nanos::from_millis(3);
        let mut store = keyspace.ns_store_mut(inf_store::NsId(16)).expect("store");
        let small: [&[u8]; 4] = [b"JSON.SET", b"s", b"$", br#"[{"t":[0,1]}]"#];
        assert_eq!(run(&small, &mut store, &cx, now), b"+OK\r\n");
        let path = b"$[?(@.t[*] == 1)]".as_slice();
        let fuel = b"-ERR predicate fuel exhausted\r\n".as_slice();
        for argv in [vec![b"JSON.GET".as_slice(), b"d", path], vec![b"JSON.MGET", b"s", b"d", path]]
        {
            let (fuel_before, walks_before) = (
                cx.node.json_path_filter_fuel_refused_cell.get(),
                cx.node.json_path_walks_refused_cell.get(),
            );
            assert_eq!(run(&argv, &mut store, &cx, now), fuel, "{argv:?}");
            assert_eq!(cx.node.json_path_filter_fuel_refused_cell.get(), fuel_before + 1);
            assert_eq!(cx.node.json_path_walks_refused_cell.get(), walks_before);
        }
        let read: [&[u8]; 3] = [b"JSON.GET", b"s", path];
        assert_eq!(run(&read, &mut store, &cx, now), b"$13\r\n[{\"t\":[0,1]}]\r\n");
    }

    /// ADR-0246 D3: a `JSON.GET` builds a filter path's VMs once a distinct
    /// text. A repeated filter argument reads its first occurrence's build and
    /// never reaches the path cache, where a repeated plain path is a cache hit
    /// an argument; every argument answers. Building per argument (each its
    /// own lookup and VMs) counts three more hits, red.
    #[test]
    fn a_repeated_filter_path_builds_once_a_command() {
        let (mut keyspace, cx) = limited_stores(&[None], r#"{"a":[{"p":1},{"p":5}]}"#);
        let now = Nanos::from_millis(3);
        let mut store = keyspace.ns_store_mut(inf_store::NsId(16)).expect("store");
        let filter = b"$.a[?(@.p > 1)]".as_slice();
        let plain = b"$.a[0].p".as_slice();
        let argv: [&[u8]; 7] = [b"JSON.GET", b"d", filter, plain, filter, filter, plain];
        let counts = || {
            let cache = cx.node.path_cache.borrow();
            (cache.hits(), cache.misses())
        };
        let (hits, misses) = counts();
        let reply = run(&argv, &mut store, &cx, now);
        let text = String::from_utf8_lossy(&reply);
        assert_eq!(text.matches(r#"[{"p":5}]"#).count(), 3, "each filter argument: {text}");
        assert_eq!(text.matches("[1]").count(), 2, "each plain argument: {text}");
        assert_eq!(counts(), (hits + 1, misses + 2), "one lookup a distinct filter text");
    }

    /// Several paths answer an object of every one, in their order, whichever
    /// of them name nothing; the first legacy path that names nothing refuses
    /// the command, before what any path after it would meet.
    #[test]
    fn several_paths_each_answer_and_the_first_missing_legacy_path_refuses() {
        let (mut keyspace, cx) = limited_stores(&[Some(16)], r#"{"a":[1,2,3,4,5,6,7,8],"n":7}"#);
        let mut store = keyspace.ns_store_mut(inf_store::NsId(16)).expect("store");
        let mut get = |paths: [&str; 2]| {
            let argv = [b"JSON.GET", b"d".as_slice(), paths[0].as_bytes(), paths[1].as_bytes()];
            let reply = run(&argv, &mut store, &cx, Nanos::from_millis(3));
            String::from_utf8(reply).expect("text")
        };
        assert_eq!(get(["$.none", "$.n"]), "$23\r\n{\"$.none\":[],\"$.n\":[7]}\r\n");
        assert_eq!(get([".n", "$.none"]), "$20\r\n{\".n\":7,\"$.none\":[]}\r\n");
        let missing = "-ERR Path '.none' does not exist\r\n";
        assert_eq!(get([".none", "$.n"]), missing);
        assert_eq!(get(["$.n", ".none"]), missing);
        assert_eq!(get(["$.n", "$..*"]).as_bytes(), SPENT, "the walk that meets the limit");
        assert_eq!(get([".none", "$..*"]), missing, "the first path's refusal stands");
    }

    /// A path is compiled before the store is read, one path or several: a
    /// refused path answers its own error on a key that is not there, never
    /// the key's null.
    #[test]
    fn a_refused_path_answers_before_the_key_is_read() {
        let (mut keyspace, cx) = limited_stores(&[None], r#"{"a":1}"#);
        let mut store = keyspace.ns_store_mut(inf_store::NsId(16)).expect("store");
        let forms: [&[&[u8]]; 3] = [&[b"$["], &[b"$.a", b"$["], &[b"$[", b"$.a"]];
        for paths in forms {
            let mut get = |key: &[u8]| {
                let argv: Vec<&[u8]> =
                    [b"JSON.GET", key].into_iter().chain(paths.iter().copied()).collect();
                String::from_utf8(run(&argv, &mut store, &cx, Nanos::from_millis(3))).expect("text")
            };
            let refused = get(b"d");
            assert!(refused.starts_with("-ERR "), "{paths:?}: {refused}");
            assert_eq!(get(b"nokey"), refused, "{paths:?} on no key");
        }
    }

    /// A read of one value keeps nothing on the heap: once its path is
    /// cached, `JSON.GET` and `JSON.MGET` allocate for no list, frame or reply
    /// tree. All they allocate is the reply's own buffer, as the same bytes
    /// written bare do, and the store's own read of the document (a debug
    /// build's re-check of the tape). The count is this thread's, from the
    /// counting allocator the crate's test binary installs, proven live by the
    /// reads that do keep a list: several paths, and a path that may name
    /// several values.
    #[test]
    fn a_read_of_one_value_allocates_nothing() {
        let (mut keyspace, cx) = limited_stores(&[None], r#"{"a":[{"p":"x"},2],"n":7}"#);
        let mut store = keyspace.ns_store_mut(inf_store::NsId(16)).expect("store");
        let now = Nanos::from_millis(3);
        let counter = inf_alloc::CountingAllocator::new();
        let counted = |read: &mut dyn FnMut()| {
            let before = counter.thread_allocations();
            read();
            counter.thread_allocations() - before
        };
        let store_read =
            counted(&mut || assert!(store.json_get(b"d", now).is_ok_and(|read| read.is_some())));
        // What a command keeps to answer `text`, in an array of `header`.
        let mut kept = |argv: &[&[u8]], header: Option<usize>, text: &str| {
            let mut bare = Vec::new();
            let written = counted(&mut || {
                let mut out = inf_wire::ReplyStream::new(Vec::new());
                let mut writer = RespWriter::new(out.open(), Protocol::Resp2);
                if let Some(count) = header {
                    writer.array_header(count);
                }
                writer.bulk_patched(|out| out.extend_from_slice(text.as_bytes()));
                bare = out.into_vec();
            });
            // The first run compiles the path into the cache.
            assert_eq!(run(argv, &mut store, &cx, now), bare, "{text}");
            let run = counted(&mut || drop(run(argv, &mut store, &cx, now)));
            run - written - store_read
        };
        for (path, text) in [
            ("$.a[0].p", r#"["x"]"#),
            ("$.a[0]", r#"[{"p":"x"}]"#),
            (".a[-1]", "2"),
            ("$.none", "[]"),
        ] {
            let at = path.as_bytes();
            assert_eq!(kept(&[b"JSON.GET", b"d", at], None, text), 0, "JSON.GET {path}");
            assert_eq!(kept(&[b"JSON.MGET", b"d", at], Some(1), text), 0, "JSON.MGET {path}");
        }
        let two = [b"JSON.GET", b"d".as_slice(), b"$.n", b"$.none"];
        let both = r#"{"$.n":[7],"$.none":[]}"#;
        assert!(kept(&two, None, both) > 0, "several paths");
        assert!(kept(&[b"JSON.GET", b"d", b"$.*.p"], None, "[]") > 0, "a wildcard");
    }

    /// ADR-0246 I2 at a command's path list: unless a filter path repeats,
    /// `CommandPaths`, which a `JSON.GET` of several paths alone makes,
    /// allocates one list, its paths', and every argument reads its own path.
    /// The count is this thread's, from the counting allocator the crate's
    /// test binary installs, proven live first; a slot list made up front
    /// counts two, red. Paths compile before the count, as `get_many`
    /// compiles them through the cache.
    #[test]
    fn a_command_path_list_allocates_once_until_a_filter_repeats() {
        let (mut keyspace, cx) = limited_stores(&[None], "{}");
        let store = keyspace.ns_store_mut(inf_store::NsId(16)).expect("store");
        let counter = inf_alloc::CountingAllocator::new();
        let before = counter.thread_allocations();
        drop(std::hint::black_box(Vec::<u8>::with_capacity(1)));
        assert_eq!(counter.thread_allocations() - before, 1, "the counter is live");
        let filter = b"$.a[?(@.p > 1)]".as_slice();
        let cases: [(&[&[u8]], Option<u64>); 4] = [
            (&[b"$.a", b"$.b", b"$.a"], Some(1)),
            (&[filter, b"$.a"], None),
            (&[filter, filter, b"$.a"], None),
            (&[b"$.a", filter, b"$.b", filter, b"$.a"], None),
        ];
        // A plain argument's program bytes, so a slot read off by one is red.
        let own = |path: &JsonPath| match path {
            JsonPath::Plain(program) => Some(program.as_bytes().to_vec()),
            JsonPath::Filtered(_) => None,
        };
        for (texts, allocations) in cases {
            let compiled = |text: &&[u8]| {
                let Ok(path) = compile(&store, &cx, text) else { panic!("{text:?} compiles") };
                path
            };
            let wanted: Vec<_> = texts.iter().map(|text| own(&compiled(text))).collect();
            let mut ready: Vec<_> = texts.iter().map(|text| Some(compiled(text))).collect();
            let before = counter.thread_allocations();
            let mut paths = CommandPaths::with_capacity(texts.len());
            for (at, &text) in texts.iter().enumerate() {
                let added = paths.add(text, || ready[at].take().ok_or(at));
                assert_eq!(added, Ok(()), "{texts:?}: argument {at}");
            }
            let counted = counter.thread_allocations() - before;
            if let Some(allocations) = allocations {
                assert_eq!(counted, allocations, "{texts:?}: the one path list");
            }
            for (at, text) in texts.iter().enumerate() {
                let path = paths.argument(at);
                assert_eq!(matches!(path, JsonPath::Filtered(_)), *text == filter, "{texts:?}");
                assert_eq!(own(path), wanted[at], "{texts:?}: argument {at} reads its own path");
            }
        }
    }

    /// The write the node replays after a restart (ADR-0244 F3's wire leg)
    /// at the store tier, its V the least limit it is admitted at: at v = V
    /// it changes the document and logs it, at V − 1 it answers the meter's
    /// error and leaves the document as it was.
    #[test]
    fn the_replayed_write_changes_its_document_at_its_own_charge() {
        let row = &charges::REPLAYED_WRITE;
        let argv: Vec<&[u8]> = row.argv().into_iter().map(str::as_bytes).collect();
        let document = charges::chain_with_zz(charges::CHAIN_DEPTH);
        let v = row.entries;
        assert!(v >= 2, "V - 1 must be a limit");
        let (mut keyspace, cx) = limited_stores(&[Some(v), Some(v - 1)], &document);
        let now = Nanos::from_millis(3);
        for (id, admitted) in [(16, true), (17, false)] {
            let mut store = keyspace.ns_store_mut(inf_store::NsId(id)).expect("store");
            let before = store.json_freeze(b"d", now).unwrap().expect("the chain");
            let reply = run(&argv, &mut store, &cx, now);
            let after = store.json_freeze(b"d", now).unwrap().expect("the chain");
            let logged = !matches!(cx.node.doc_log.borrow().intent, DocLogIntent::None);
            assert_eq!(reply == SPENT, !admitted, "ns {id}: {}", String::from_utf8_lossy(&reply));
            assert_eq!(after != before, admitted, "ns {id}: the document changed");
            assert_eq!(logged, admitted, "ns {id}: the write logged");
            cx.node.doc_log.borrow_mut().clear();
        }
    }

    /// What `handler` answers behind an earlier reply of its stream, and
    /// settles to, under a meter of `entries`.
    fn under_meter(
        entries: u64,
        limit: inf_store::ReplyLimit,
        handler: impl FnOnce(JsonReply<'_, '_>) -> Settled,
    ) -> (String, Settled) {
        #[allow(clippy::disallowed_methods, reason = "test-only: a command's meter, lowered")]
        let meter = EntryMeter::with_limit(entries);
        let mut out = inf_wire::ReplyStream::new(Vec::new());
        let settled = {
            let mut writer = RespWriter::new(out.open(), Protocol::Resp2);
            writer.simple("EARLIER");
            handler(JsonReply::open(&mut writer, limit, meter))
        };
        (String::from_utf8(out.into_vec()).expect("an ASCII fixture"), settled)
    }

    /// The whole of a refused command's stream.
    const SPENT_BEHIND_EARLIER: &str = "+EARLIER\r\n-ERR path examined too many entries\r\n";

    /// ADR-0217 D6: a reply writer the meter stops answers the meter's line
    /// alone, whatever it had written, and the command counts one refused
    /// walk. Each command is answered at what its walk and its text come to;
    /// one entry less pays for the walk and not for the writer's last block.
    #[test]
    fn a_reply_writer_the_meter_stops_leaves_its_refusal_alone() {
        let mut keyspace_store = inf_store::Keyspace::new(
            Default::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        let cx = ConnCx::try_default().expect("fixture cache allocation");
        let now = Nanos::from_millis(1);
        let key = "k".repeat(1000);
        let doc = format!(r#"{{"a":1,"{key}":"{}"}}"#, "x".repeat(1000));
        let set = run(&[b"JSON.SET", b"doc", b"$", doc.as_bytes()], &mut store, &cx, now);
        assert_eq!(set, b"+OK\r\n");
        let limit = store.doc_reply_limit();
        // A reply of one value, of matches in an array, of paths in an object.
        // `{"a":1,"<1000>":"<1000>"}`: 2,014 bytes, 32 blocks.
        let whole = 32;
        for (argv, answered_at) in [
            (vec![b"JSON.GET".as_slice(), b"doc", b"."], whole),
            (vec![b"JSON.GET".as_slice(), b"doc", b"$"], whole),
            (vec![b"JSON.GET".as_slice(), b"doc", b"$", b"$.a"], 1 + whole),
        ] {
            let at = |entries: u64, store: &mut StoreMut<'_>| {
                under_meter(entries, limit, |reply| get(&argv[..], store, &cx, now, reply))
            };
            let (answer, settled) = at(answered_at, &mut store);
            assert_eq!(settled.verdict(), ReplyVerdict::Served, "{argv:?}: {answer:?}");
            for entries in [answered_at - 1, answered_at - whole] {
                let (answer, settled) = at(entries, &mut store);
                assert_eq!(answer, SPENT_BEHIND_EARLIER, "{argv:?} at {entries}");
                assert_eq!(settled.verdict(), ReplyVerdict::Declined);
                assert_eq!(settled.walks_refused(), 1, "{argv:?}");
            }
        }
        // The length's 2 entries, each key's entry and its copy: 1 block and
        // 16. The second key's copy is refused behind a header and a key.
        let argv: [&[u8]; 3] = [b"JSON.OBJKEYS", b"doc", b"$"];
        let at = |entries: u64, store: &mut StoreMut<'_>| {
            under_meter(entries, limit, |reply| obj_keys(&argv[..], store, &cx, now, reply))
        };
        let answered_at = 2 + (1 + 1) + (1 + 16);
        let (answer, settled) = at(answered_at, &mut store);
        assert_eq!(settled.verdict(), ReplyVerdict::Served);
        assert_eq!(answer, format!("+EARLIER\r\n*1\r\n*2\r\n$1\r\na\r\n$1000\r\n{key}\r\n"));
        for entries in [answered_at - 1, answered_at - 16] {
            let (answer, settled) = at(entries, &mut store);
            assert_eq!(answer, SPENT_BEHIND_EARLIER, "OBJKEYS at {entries}");
            assert_eq!(settled.walks_refused(), 1);
        }
    }

    /// ADR-0217 I4: a pop whose reply the meter stops is refused before its
    /// commit: no reply byte, no store write and no doc-log capture.
    #[test]
    fn a_pop_reply_the_meter_stops_applies_nothing() {
        for (path, shape) in [(b"$[0][0]".as_slice(), "*1\r\n"), (b"[0][0]", "")] {
            let budget = inf_store::StoreConfig::default().doc_max_reply_bytes;
            let (mut keyspace, element) = pop_store(budget);
            let mut store = keyspace.db_mut(0);
            let cx = durable_cx(usize::MAX, usize::MAX);
            let now = Nanos::from_millis(2);
            let limit = store.doc_reply_limit();
            let before = store.json_freeze(b"p", now).unwrap().expect("fixture document");
            let argv: [&[u8]; 3] = [b"JSON.ARRPOP", b"p", path];
            let at = |entries: u64, store: &mut StoreMut<'_>| {
                under_meter(entries, limit, |reply| arr_pop(&argv[..], store, &cx, now, reply))
            };
            // Two indexes, the pop's length and its element, and 40,002
            // bytes of text: 626 blocks.
            let (planned, blocks) = (2 + 2, 626);
            for entries in [planned, planned + blocks - 1] {
                let (answer, settled) = at(entries, &mut store);
                assert_eq!(answer, SPENT_BEHIND_EARLIER, "{path:?} at {entries}");
                assert_eq!(settled.walks_refused(), 1);
                let after = store.json_freeze(b"p", now).unwrap().expect("fixture document");
                assert!(after == before, "the refused pop changed the document");
                let intent = &cx.node.doc_log.borrow().intent;
                assert!(matches!(intent, DocLogIntent::None), "doc-log intent {intent:?}");
            }
            let (answer, settled) = at(planned + blocks, &mut store);
            assert_eq!(settled.verdict(), ReplyVerdict::Served, "{answer:.80}");
            let element = String::from_utf8(element).expect("an ASCII fixture");
            assert_eq!(answer, format!("+EARLIER\r\n{shape}$40002\r\n{element}\r\n"));
            let after = store.json_freeze(b"p", now).unwrap().expect("fixture document");
            assert!(after != before, "the answered pop applied");
        }
    }

    /// A delta record counts at least one match (the log decoder refuses
    /// zero), so a committed edit whose match set cannot be that count is
    /// logged as its full post-image, which replay always accepts, never a
    /// cell panic. `apply` reports a result per raw match today; the test
    /// empties the set by hand to reach the one state the type rules out.
    #[test]
    fn a_committed_edit_without_a_delta_count_logs_its_full_image() {
        let mut keyspace_store = inf_store::Keyspace::new(
            Default::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        let cx = durable_cx(usize::MAX, usize::MAX);
        let now = Nanos::from_millis(1);
        let set = run(&[b"JSON.SET", b"doc", b"$", br#"{"arr":[1]}"#], &mut store, &cx, now);
        assert_eq!(set, b"+OK\r\n");
        cx.node.doc_log.borrow_mut().clear();
        let op = ApplyOp::Clear;
        #[allow(clippy::disallowed_methods, reason = "test-only: the planned command's meter")]
        let mut meter = EntryMeter::new();
        let planned = mutate(&mut store, &cx, b"doc", b"$.arr", &op, now, &mut meter);
        let Ok((program, mut outcome)) = planned else {
            panic!("the fixture edit plans");
        };
        assert!(outcome.document.is_some(), "the fixture edit applies");
        outcome.results.clear();
        let edit = PathEdit { key: b"doc", log: program.log(), op: &op, outcome: &outcome };
        let committed = commit(&mut store, &edit, &cx, now);
        assert!(matches!(committed, CommitOutcome::Committed), "the edit commits");
        let intent = &cx.node.doc_log.borrow().intent;
        assert!(matches!(intent, DocLogIntent::Full), "doc-log intent {intent:?}");
        let get = run(&[b"JSON.GET", b"doc", b"$"], &mut store, &cx, now);
        assert_eq!(String::from_utf8_lossy(&get), "$12\r\n[{\"arr\":[]}]\r\n");
    }

    /// `json_reply_refusals_cell` and `json_reply_refused_bytes_cell`
    /// (ADR-0099 A1's observables): a refused reply counts one and the
    /// bytes it built before its rollback, a `JSON.MGET` too, whose whole
    /// array is one reply (ADR-0173 D3); a served or declined reply counts
    /// nothing; both folds saturate. `$[0,0]` over `[[1,2,3]]` answers
    /// `*2\r\n:3\r\n:3\r\n` (12 B): at 11 B the header and the first count
    /// (8 B) are written, then the second count crosses.
    #[test]
    fn reply_refusals_fold_into_this_cells_counters() {
        let config = inf_store::StoreConfig { doc_max_reply_bytes: 11, ..Default::default() };
        let mut keyspace_store = inf_store::Keyspace::new(
            config,
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        let cx = durable_cx(usize::MAX, usize::MAX);
        let now = Nanos::from_millis(1);
        let node = &cx.node;
        let refusals = &node.json_reply_refusals_cell;
        let refused_bytes = &node.json_reply_refused_bytes_cell;
        let counters = || (refusals.get(), refused_bytes.get());
        assert_eq!(run(&[b"JSON.SET", b"k", b"$", b"[[1,2,3]]"], &mut store, &cx, now), b"+OK\r\n");
        assert_eq!(run(&[b"JSON.ARRLEN", b"k", b"$[0]"], &mut store, &cx, now), b"*1\r\n:3\r\n");
        assert_eq!(counters(), (0, 0), "a served reply counts nothing");
        let refused = run(&[b"JSON.ARRLEN", b"k", b"$[0,0]"], &mut store, &cx, now);
        assert_eq!(refused, b"-ERR reply too large\r\n");
        assert_eq!(counters(), (1, 8), "one refusal, the 8 B it rolled back");
        let declined = run(&[b"JSON.ARRLEN", b"k", b"$["], &mut store, &cx, now);
        assert!(declined.starts_with(b"-ERR"), "{}", String::from_utf8_lossy(&declined));
        assert_eq!(counters(), (1, 8), "a declined reply counts nothing");
        // One account for the whole array: its header (4 B) is written,
        // then the first bulk `[[[1,2,3]]]` (18 B) crosses 11 B and the
        // whole reply is refused: one refusal, of the header and the bytes
        // the crossing bulk built before its rollback.
        let mget = run(&[b"JSON.MGET", b"k", b"k", b"$"], &mut store, &cx, now);
        assert_eq!(mget, b"-ERR reply too large\r\n");
        let (refusal_count, bytes) = counters();
        assert_eq!(refusal_count, 2, "one refusal for the whole array");
        assert!(bytes > 8 + 4, "the header and the crossing bulk's built bytes: {bytes}");
        refusals.set(u64::MAX);
        refused_bytes.set(u64::MAX);
        let refused = run(&[b"JSON.ARRLEN", b"k", b"$[0,0]"], &mut store, &cx, now);
        assert_eq!(refused, b"-ERR reply too large\r\n");
        assert_eq!(counters(), (u64::MAX, u64::MAX), "both folds saturate");
    }

    /// JSON text: `levels` nested arrays around `0`.
    fn nested_arrays(levels: usize) -> String {
        format!("{}0{}", "[".repeat(levels), "]".repeat(levels))
    }

    /// JSON text: `levels` nested objects `{"a":…}` around `0`.
    fn nested_objects(levels: usize) -> String {
        format!("{}0{}", r#"{"a":"#.repeat(levels), "}".repeat(levels))
    }

    /// The canonical bytes and version of `key`.
    fn state_of(store: &mut StoreMut<'_>, key: &[u8], now: Nanos) -> (Vec<u8>, u32) {
        let version = store.json_get(key, now).unwrap().expect("fixture document").version;
        (store.json_freeze(key, now).unwrap().expect("fixture document"), version)
    }

    /// ADR-0169 I5(a): a refused path mutation leaves the document's bytes
    /// and version and the doc-log intent untouched. Each deepening command
    /// composes depth 129 from an operand of at most 128 levels, and a
    /// `STRAPPEND` grows a body one byte past the stored-document bound.
    /// The executor, not `execute_json`, clears the doc-log scratch, so the
    /// test clears it after setup and before each refused command.
    #[test]
    fn path_refusals_change_nothing() {
        let mut keyspace_store = inf_store::Keyspace::new(
            Default::default(),
            &inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0,
        );
        let mut store = keyspace_store.db_mut(0);
        let cx = durable_cx(usize::MAX, usize::MAX);
        let now = Nanos::from_millis(1);
        let (arrays, objects) = (nested_arrays(DEPTH_FIXTURE), nested_objects(DEPTH_FIXTURE));
        let finding = nested_arrays(DEPTH_FIXTURE + 1);
        let string_len = STORED_BODY_MAX - 10 - 99;
        let big = format!(r#"{{"s":"{}"}}"#, "x".repeat(string_len));
        let fixtures: [(&[u8], &[u8]); 5] = [
            (b"replace", br#"{"d":[0]}"#),
            (b"member", br#"{"d":{}}"#),
            (b"array", br#"{"d":[]}"#),
            (b"root", b"[]"),
            (b"size", big.as_bytes()),
        ];
        for (key, json) in fixtures {
            assert_eq!(run(&[b"JSON.SET", key, b"$", json], &mut store, &cx, now), b"+OK\r\n");
        }
        let payload = format!(r#""{}""#, "y".repeat(100));
        let nesting = b"-ERR document nesting too deep\r\n".as_slice();
        let refused: [(&[&[u8]], &[u8]); 7] = [
            (&[b"JSON.SET", b"replace", b"$.d[0]", arrays.as_bytes()], nesting),
            (&[b"JSON.SET", b"member", b"$.d.x", arrays.as_bytes()], nesting),
            (&[b"JSON.MERGE", b"replace", b"$.d[0]", objects.as_bytes()], nesting),
            (&[b"JSON.ARRAPPEND", b"array", b"$.d", arrays.as_bytes()], nesting),
            (&[b"JSON.ARRINSERT", b"array", b"$.d", b"0", arrays.as_bytes()], nesting),
            (&[b"JSON.ARRAPPEND", b"root", b"$", finding.as_bytes()], nesting),
            (
                &[b"JSON.STRAPPEND", b"size", b"$.s", payload.as_bytes()],
                b"-ERR document too large\r\n",
            ),
        ];
        for (argv, want) in refused {
            let before = state_of(&mut store, argv[1], now);
            cx.node.doc_log.borrow_mut().clear();
            let reply = run(argv, &mut store, &cx, now);
            let shown = String::from_utf8_lossy(&argv[..2].join(&b' ')).into_owned();
            assert_eq!(String::from_utf8_lossy(&reply), String::from_utf8_lossy(want), "{shown}");
            assert!(
                state_of(&mut store, argv[1], now) == before,
                "{shown}: the refusal changed it"
            );
            let intent = &cx.node.doc_log.borrow().intent;
            assert!(matches!(intent, DocLogIntent::None), "{shown}: doc-log intent {intent:?}");
        }
    }

    /// The operand nesting that composes depth 129 at every fixture site
    /// above: two enclosing containers (`$.d[0]`, `$.d.x`, `$.d`'s elements).
    const DEPTH_FIXTURE: usize = 127;
    /// The largest stored body: the record value cap less the document value
    /// prefix (15) and the idoc header (8).
    const STORED_BODY_MAX: usize = (1 << 24) - 1 - 15 - 8;
}
