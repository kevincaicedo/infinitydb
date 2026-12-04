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
use inf_wire::{CommandRow, Fan, OpenReply, OwnedReply, RespWriter, SubId};

use super::guards::{
    Admission, ConnState, ExecGuards, ExecPass, GuardOutcome, NodeFacts, OwnerNs, Routed, admit,
};
use super::{ConnKey, PlaneObserver, Shared};

#[cfg(test)]
#[path = "table_lane_tests.rs"]
mod table_lane_tests;

/// One table command of a connection's queue, answered in full: the reply
/// to stage in its pipeline position, or `None` when the connection is gone.
pub(super) fn dispatch_table<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Rc<Shared<O, F>>,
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
            let mut w = RespWriter::new(reply.reply(), proto);
            route(shared, routed, conn.ns, &mut w);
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

/// The form's placement. A table command's owners receive it as a typed op
/// and run their own half; a `Local` form runs on the connection's cell.
fn route<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    routed: Routed,
    ns: crate::exec::ConnNamespace,
    w: &mut RespWriter<'_>,
) {
    match routed.fan() {
        Fan::Local => {
            let owner = OwnerNs::at(&shared.store.borrow(), ns);
            match ExecGuards::check(routed.resolved(), &owner) {
                GuardOutcome::Run(pass) => run(shared, pass, w),
                GuardOutcome::Refuse(refusal) => refusal.write(w),
            }
        }
    }
}

/// The handlers, one arm a form (ADR-0143 D4, A2.3).
fn run<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    pass: ExecPass,
    w: &mut RespWriter<'_>,
) {
    let run = &shared.node.table_handlers_run_cell;
    run.set(run.get() + 1);
    match pass.sub() {
        // Not served here: no shipped row names these forms until their
        // handlers take the arms with the rows (ADR-0143 A1.1 step 4).
        SubId::IdxCreate | SubId::IdxDrop | SubId::IdxList | SubId::IdxRebuild | SubId::Ql => {
            not_served(&pass, w)
        }
    }
}

fn not_served(pass: &ExecPass, w: &mut RespWriter<'_>) {
    w.error(&format!("ERR '{}' is not served by this build", pass.resolved().name()));
}
