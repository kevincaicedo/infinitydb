//! The subscribe family's canaries (ADR-0248 D1), each another order of the
//! steps [`publish`](super::publish) takes: none is in a plain build.

#[cfg(inf_canary_push_confirm_before_ack)]
use inf_wire::Refusal;

use super::publish::flush_sub_deltas;
use super::*;

/// The effective points ADR-0248 D1 forbids: off the barrier, a delivery
/// target, or out of the lists, at dispatch, the confirmation queued behind
/// the replies owed once the deltas are acknowledged.
#[cfg(inf_canary_push_effective_at_dispatch)]
pub(super) async fn effective_at_dispatch<
    'u,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    (verb, kind, names): (SubVerb, SubKind, &[&[u8]]),
    pending: &mut Window<'u>,
) -> bool {
    let mut frames = OpenReply::new(shared.take_reply_buf());
    let Some((side, changes)) = shared.with_conn(key, |conn| {
        let (side, cx) = (conn.side(), &mut conn.cx);
        let changes = match verb {
            SubVerb::Subscribe => {
                let out = frames.reply();
                pubsub::apply_subscribe(names, kind, HeldOn::ContextAlone, cx, out)
                    .unwrap_or_default()
            }
            SubVerb::Unsubscribe => {
                pubsub::apply_unsubscribe(pubsub::Ends::whole(names), kind, cx, frames.reply())
            }
        };
        (side, changes)
    }) else {
        return false;
    };
    let mut notes = SubNotes::new();
    for name in changes {
        let mut registry = shared.pubsub.borrow_mut();
        match verb {
            SubVerb::Subscribe => {
                let reservation = registry.reserve(kind, vec![name], key);
                notes.extend(reservation.transitions().map(|name| (kind, name.to_vec(), 1)));
                registry.commit(reservation, &Confirming::over_no_window(side));
            }
            SubVerb::Unsubscribe => {
                if registry.leave(kind, &name, key, &Confirming::over_no_window(side)) {
                    notes.push((kind, name, -1));
                }
            }
        }
    }
    flush_sub_deltas(shared, units, notes).await;
    pending.push_back(PendingReply::Done(frames.finish()));
    true
}

/// A subscription confirmed at its dispatch, its deltas shipped after.
#[cfg(inf_canary_push_confirm_before_ack)]
pub(super) async fn confirm_before_ack<
    'u,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    kind: SubKind,
    names: &[&[u8]],
    drained: Drained<'_>,
) -> bool {
    let mut frames = OpenReply::new(shared.take_reply_buf());
    let cells = shared.cells;
    let gain = |conn: &mut Conn| {
        let admitted = conn.admit_names(names, kind, cells)?;
        Ok::<_, Refusal>(conn.subscribe_names(admitted, cells, frames.reply()))
    };
    let Some(Ok(added)) = shared.with_conn(key, gain) else { return false };
    let frames = frames.finish();
    let reservation = shared.pubsub.borrow_mut().reserve(kind, added, key);
    let notes = reservation.transitions().map(|name| (kind, name.to_vec(), 1)).collect();
    let step = ConfirmStep::Subscribe { reservation, frames: &frames };
    let (emitted, _) =
        shared.conns.borrow_mut().confirm(drained.split(), &mut shared.pubsub.borrow_mut(), step);
    flush_sub_deltas(shared, units, notes).await;
    emitted != Emitted::Vacant
}

/// An unsubscription out of the lists at its dispatch and confirmed once its
/// deltas are acknowledged.
#[cfg(inf_canary_push_unsub_at_dispatch)]
pub(super) async fn unsub_at_dispatch<
    'u,
    O: PlaneObserver + 'static,
    F: SegmentFs + Clone + 'static,
>(
    shared: &'u Rc<Shared<O, F>>,
    units: &'u GateUnits,
    key: ConnKey,
    kind: SubKind,
    names: &[&[u8]],
    drained: Drained<'_>,
) -> bool {
    let (_, grant) = drained.split();
    let ends = pubsub::Ends::whole(names);
    let mut frames = OpenReply::new(shared.take_reply_buf());
    let Some((side, changes)) = shared.with_conn(key, |conn| {
        (conn.side(), pubsub::apply_unsubscribe(ends, kind, &mut conn.cx, frames.reply()))
    }) else {
        return false;
    };
    let mut notes = SubNotes::new();
    for name in changes {
        let permit = Confirming::over_no_window(side);
        if shared.pubsub.borrow_mut().leave(kind, &name, key, &permit) {
            notes.push((kind, name, -1));
        }
    }
    flush_sub_deltas(shared, units, notes).await;
    let frames = frames.finish();
    shared.with_conn(key, |conn| conn.emit(grant, &frames)).is_some()
}
