//! The table lane (ADR-0143 D4, A1.5): a command the legacy registry does
//! not hold and the command table does, from the pump to its handler. The
//! fork is the registry lookup's miss arm, at the inline lane's routing
//! question and at the pump; nothing else decides old or table. A table
//! command always runs on the pump, in its pipeline position, and is never
//! staged or run inline.
//!
//! Its order: the origin's judgement ([`admit`]), the form's placement, the
//! owner's half, then one `match` on the form's [`SubId`] whose arms are
//! handlers. That `match` names every form, so a form with no arm does not
//! build.

use std::rc::Rc;

use inf_log::fs::SegmentFs;
use inf_wire::{CommandRow, Fan, OpenReply, OwnedReply, Protocol, RespWriter, SubId};

use super::guards::{
    Admission, ConnState, ExecGuards, ExecPass, GuardOutcome, NodeFacts, OwnerNs, admit,
};
use super::{ConnKey, GateUnits, PlaneObserver, Shared};

#[cfg(test)]
#[path = "table_lane_tests.rs"]
mod table_lane_tests;

/// One table command of a connection's queue, answered in full: the reply
/// to stage in its pipeline position, or `None` when the connection is gone.
pub(super) async fn dispatch_table<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    key: ConnKey,
    row: &'static CommandRow,
    argv: &[&[u8]],
) -> Option<OwnedReply> {
    let (proto, conn) = shared.with_conn(key, |c| (c.cx.proto, ConnState::of(&c.cx)))?;
    let node = NodeFacts { loading: shared.loading.get() };
    let mut reply = OpenReply::new(shared.take_reply_buf());
    match admit(row, argv, &conn, &node) {
        Admission::Unknown => crate::exec::unknown_command_reply(argv, proto, reply.reply()),
        Admission::Unresolved(refusal) => refusal.write(&mut RespWriter::new(reply.reply(), proto)),
        Admission::Refused(refusal) => {
            note_resolved(shared);
            refusal.write(&mut RespWriter::new(reply.reply(), proto));
        }
        Admission::Routed(routed) => {
            note_resolved(shared);
            let checked = match routed.fan() {
                // `ByStatement` runs on the connection's cell until its
                // statement compiles, so its guards are `Local`'s.
                Fan::Local | Fan::ByStatement => {
                    let owner = OwnerNs::at(&shared.store.borrow(), conn.ns);
                    ExecGuards::check(routed.resolved(), &owner)
                }
            };
            match checked {
                GuardOutcome::Run(pass) => {
                    shared.recycle_reply_buf(reply.finish().into_bytes());
                    return Some(run(shared, units, pass, proto, argv).await);
                }
                GuardOutcome::Refuse(refusal) => {
                    refusal.write(&mut RespWriter::new(reply.reply(), proto));
                }
            }
        }
    }
    Some(reply.finish())
}

fn note_resolved<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
) {
    let resolved = &shared.node.table_commands_resolved_cell;
    resolved.set(resolved.get() + 1);
}

/// The handlers, one arm a form (ADR-0143 D4, A2.3). A table command's
/// owners receive it as a typed op and run their own half; a `Local` form
/// runs on the connection's cell, the origin of an `INF.IDX` program.
async fn run<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
    units: &GateUnits,
    pass: ExecPass,
    proto: Protocol,
    argv: &[&[u8]],
) -> OwnedReply {
    let run = &shared.node.table_handlers_run_cell;
    run.set(run.get() + 1);
    match pass.sub() {
        SubId::IdxCreate => super::idx_ddl::create(shared, units, proto, argv).await,
        SubId::IdxDrop => super::idx_ddl::drop_index(shared, units, proto, argv).await,
        SubId::IdxList => super::idx_ddl::list(shared, units, proto).await,
        SubId::IdxRebuild => super::idx_ddl::rebuild(shared, units, proto, argv).await,
        #[cfg(feature = "query")]
        SubId::Ql => super::query::ql(shared, units, proto, argv).await,
        // A build without the query surface serves no statement.
        #[cfg(not(feature = "query"))]
        SubId::Ql => not_served(shared, &pass, proto),
    }
}

#[cfg(not(feature = "query"))]
fn not_served<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    pass: &ExecPass,
    proto: Protocol,
) -> OwnedReply {
    let text = format!("ERR '{}' is not served by this build", pass.resolved().name());
    let mut reply = OpenReply::new(shared.take_reply_buf());
    RespWriter::new(reply.reply(), proto).error(&text);
    reply.finish()
}
