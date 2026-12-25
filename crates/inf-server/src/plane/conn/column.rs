//! Which column of its connection's account a byte of the output is charged
//! to, held by the types that may write one (ADR-0249 D2, D8). A reply enters
//! with a receiver its command was promised, spent for it; a message a
//! publish delivers enters rendered as one, and takes no receiver. The tests
//! of a reservation read the replies' column alone, so no message stands in
//! a command's way.

use inf_fabric::limits::REPLY_CHUNK_BYTES_MAX;
use inf_wire::{Columns, Protocol, ReplyBuf, ReplyStream};

use super::MessageFrame;
use crate::pubsub::CONFIRMATION_BYTES_MAX;

/// What a command reserves of its connection before its first effect: the
/// receivers of the whole command, one chunk each (ADR-0249 D8).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::plane) struct Wants {
    receivers: u32,
}

impl Wants {
    /// One receiver, whatever the reply's length turns out to be.
    pub(in crate::plane) const ONE: Wants = Wants { receivers: 1 };

    /// No receiver.
    pub(in crate::plane) const NONE: Wants = Wants { receivers: 0 };

    /// A receiver for each of a command's `legs`.
    pub(in crate::plane) fn legs(legs: u32) -> Wants {
        Wants { receivers: legs }
    }

    /// What of these `grant` does not hold.
    pub(super) fn beyond(self, grant: &ReplyGrant) -> Wants {
        Wants { receivers: self.receivers.saturating_sub(grant.receivers) }
    }

    /// As many of these as `room` holds.
    pub(super) fn within(self, room: u32) -> Wants {
        Wants { receivers: self.receivers.min(room) }
    }

    #[cfg(test)]
    pub(in crate::plane) fn for_test(receivers: u32) -> Wants {
        Wants { receivers }
    }
}

/// The receipt of a receiver spent on a reply: what the output opens a reply
/// for. A command's grant, a run's command and a stream's chunk give one, and
/// nothing else does, so no reply is written with no receiver:
///
/// ```compile_fail,E0423
/// let _ = inf_server::Spent(());
/// ```
#[must_use = "a receiver is spent on the reply it was promised for"]
#[derive(Debug)]
pub struct Spent(());

/// A command's promised receivers until its reply is settled: neither `Clone`
/// nor `Copy`, and spent by value, so its charge leaves the account once. A
/// message is charged by its own bytes, never under a grant:
///
/// ```compile_fail,E0560
/// fn own_frames(frames: inf_wire::OwnedReply) -> inf_server::ReplyGrant {
///     inf_server::ReplyGrant { frames }
/// }
/// ```
///
/// ```compile_fail,E0277
/// fn cloned<T: Clone>() {}
/// cloned::<inf_server::ReplyGrant>();
/// ```
#[must_use = "a grant's charge returns to its connection's account"]
#[derive(Debug)]
pub struct ReplyGrant {
    receivers: u32,
}

impl ReplyGrant {
    /// The grant of a slot that cannot send: it reserves nothing, so its
    /// queue's run-out never waits on an account, and its reply is dropped
    /// (ADR-0249 D10).
    pub(in crate::plane) fn unlinked(wants: Wants) -> ReplyGrant {
        ReplyGrant { receivers: wants.receivers }
    }

    /// The receivers `wants` names join the account's `promised`.
    #[inline]
    pub(super) fn promise(wants: Wants, promised: &mut u32) -> ReplyGrant {
        *promised += wants.receivers;
        ReplyGrant { receivers: wants.receivers }
    }

    /// A grant of nothing, whatever its command wants.
    #[cfg(inf_canary_reply_receiver_unreserved)]
    pub(super) fn unreserved_for_plant() -> ReplyGrant {
        ReplyGrant { receivers: 0 }
    }

    /// The receivers leave the account's `promised` for the reply they were
    /// promised for.
    #[inline]
    pub(super) fn spend(self, promised: &mut u32) -> Spent {
        debug_assert!(*promised >= self.receivers, "an account releases what it promised");
        *promised -= self.receivers;
        Spent(())
    }

    /// One chunk of the stream that holds this grant until its last: each
    /// lands in the stream's receiver, which is written into `out` before the
    /// next is asked for.
    pub(super) fn chunk(&self) -> Spent {
        Spent(())
    }

    pub(super) fn receivers(&self) -> u32 {
        self.receivers
    }

    /// The reply bytes its receivers hold.
    #[inline]
    pub(in crate::plane) fn bytes(&self) -> usize {
        self.receivers as usize * REPLY_CHUNK_BYTES_MAX
    }

    /// The receivers of `more` too, promised to the same command.
    pub(super) fn join(self, more: ReplyGrant) -> ReplyGrant {
        ReplyGrant { receivers: self.receivers + more.receivers }
    }

    /// What is past `wants` leaves the account's `promised`.
    pub(super) fn narrow(&mut self, wants: Wants, promised: &mut u32) {
        let past = self.receivers.saturating_sub(wants.receivers);
        debug_assert!(*promised >= past, "an account releases what it promised");
        *promised -= past;
        self.receivers -= past;
    }

    /// The command's legs, a receiver each: one at the least, which its reply
    /// was promised.
    pub(in crate::plane) fn legs(&self) -> LegReceivers {
        LegReceivers { held: u16::try_from(self.receivers).unwrap_or(u16::MAX).max(1), out: 0 }
    }
}

/// The receivers PARSE's stage holds for the commands of one connection it
/// stages, promised together: a command takes its own before it is staged, so
/// each is promised before its command's effect (ADR-0249 D8), and the test of
/// the account runs once a run. Spent by value, as a [`ReplyGrant`] is, what
/// no command took with the rest; empty with nothing staged.
#[must_use = "a run's charge returns to its connection's account"]
#[derive(Debug, Default)]
pub(in crate::plane) struct ReplyRun {
    receivers: u32,
    left: u32,
}

impl ReplyRun {
    /// `receivers` join the account's `promised`; `None` for none.
    #[must_use = "a promised receiver returns to its connection's account"]
    pub(super) fn promise(receivers: u32, promised: &mut u32) -> Option<ReplyRun> {
        *promised += receivers;
        (receivers > 0).then_some(ReplyRun { receivers, left: receivers })
    }

    /// A run that reserves nothing and has a receiver for every command: a
    /// slot's that cannot send (ADR-0249 D10), or a plant's.
    pub(super) fn unreserved() -> ReplyRun {
        ReplyRun { receivers: 0, left: u32::MAX }
    }

    pub(in crate::plane) fn is_empty(&self) -> bool {
        self.receivers == 0
    }

    /// One command's receiver, spent on the reply it opens as it executes;
    /// `None` where the run has none left.
    #[must_use = "a receiver is spent on the reply it was promised for"]
    #[inline]
    pub(in crate::plane) fn take(&mut self) -> Option<Spent> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        // Canary: the receiver is a buffer, allocated and freed a command.
        #[cfg(inf_canary_reply_reserve_allocates)]
        drop(core::hint::black_box(vec![0u8; REPLY_CHUNK_BYTES_MAX]));
        Some(Spent(()))
    }

    /// Every receiver leaves the account's `promised`, as the run's replies
    /// are written.
    pub(super) fn leave(self, promised: &mut u32) {
        debug_assert!(*promised >= self.receivers, "an account releases what it promised");
        *promised -= self.receivers;
    }
}

/// What an account's replies hold, the one thing a reservation is tested
/// against (ADR-0249 D8). What its messages hold is no part of it:
///
/// ```compile_fail,E0609
/// fn read(held: inf_server::RepliesHeld) -> usize {
///     held.pushes
/// }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct RepliesHeld {
    /// Receivers promised, their replies not yet in the output.
    promised: u32,
    /// The capacities of the output's blocks that hold replies alone.
    whole: usize,
    /// The reply bytes of the blocks a message entered.
    mixed: usize,
}

impl RepliesHeld {
    #[inline]
    pub(super) fn new(promised: u32, out: Columns) -> RepliesHeld {
        RepliesHeld { promised, whole: out.whole(), mixed: out.mixed() }
    }

    /// `promised` beside an output that holds nothing.
    #[inline]
    pub(super) fn beside_nothing(promised: u32) -> RepliesHeld {
        RepliesHeld { promised, whole: 0, mixed: 0 }
    }

    /// The column with `whole` in place of its blocks' capacities.
    #[cfg(any(
        inf_canary_reply_prefix_uncharged,
        inf_canary_reply_push_takes_room,
        inf_canary_reply_wake_counts_kept
    ))]
    pub(super) fn with_whole_for_plant(self, whole: usize) -> RepliesHeld {
        RepliesHeld { whole, ..self }
    }

    /// The column in whole chunks, each term rounded up alone.
    #[inline]
    pub(super) fn chunks(self) -> usize {
        self.promised as usize + chunks_of(self.whole) + chunks_of(self.mixed)
    }

    /// The column in bytes, for its gauge.
    #[inline]
    pub(super) fn bytes(self) -> usize {
        self.promised as usize * REPLY_CHUNK_BYTES_MAX + self.whole + self.mixed
    }

    /// Whether `wants` fits beside it under a bound of `receivers`.
    #[inline]
    pub(super) fn fits(self, wants: Wants, receivers: u32) -> bool {
        self.chunks() + wants.receivers as usize <= receivers as usize
    }

    /// The receivers that fit beside it under a bound of `receivers`.
    #[inline]
    pub(super) fn room(self, receivers: u32) -> u32 {
        u32::try_from(self.chunks()).map_or(0, |held| receivers.saturating_sub(held))
    }
}

/// `bytes` of buffers in whole chunks, rounded up. The bytes of buffers are at
/// most `isize::MAX`, so the sum does not wrap, which `div_ceil` cannot know:
/// a reservation runs this twice.
#[inline]
fn chunks_of(bytes: usize) -> usize {
    const _: () = assert!(REPLY_CHUNK_BYTES_MAX.is_power_of_two(), "a chunk is a power of two");
    (bytes + REPLY_CHUNK_BYTES_MAX - 1) >> REPLY_CHUNK_BYTES_MAX.ilog2()
}

/// The next step of a subscribe-family command: the names it confirms, and
/// what it reserves for them before its first effect (ADR-0249 D2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::plane) struct ConfirmWindow {
    /// The names of the step; none where a bare form holds none, which one
    /// frame answers.
    pub(in crate::plane) count: usize,
    /// The most their confirmations are, in bytes: what the step asks its
    /// block for before it writes one.
    pub(in crate::plane) bytes: usize,
    /// The receivers those bytes fill.
    pub(in crate::plane) wants: Wants,
}

/// The window that begins at the first of `names`: as many as an account of
/// `receivers` holds the confirmations of, and one at the least. A name whose
/// confirmation alone is past the account asks for all of it, and is charged
/// its length as it enters, as a reply rendered whole is.
pub(in crate::plane) fn confirm_window<'n>(
    names: impl Iterator<Item = &'n [u8]>,
    receivers: u32,
) -> ConfirmWindow {
    // Canary: a window is a receiver wide, whatever the account holds.
    let receivers = if cfg!(inf_canary_reply_confirm_in_windows) { 1 } else { receivers };
    let most = receivers as usize * REPLY_CHUNK_BYTES_MAX;
    let (mut count, mut bytes) = (0, 0);
    for name in names {
        let with_name = bytes + name.len() + CONFIRMATION_BYTES_MAX;
        if count > 0 && with_name > most {
            break;
        }
        (count, bytes) = (count + 1, with_name);
    }
    let bytes = bytes.max(CONFIRMATION_BYTES_MAX);
    let filled = u32::try_from(chunks_of(bytes)).unwrap_or(receivers);
    ConfirmWindow { count, bytes, wants: Wants { receivers: filled.min(receivers) } }
}

/// The receipt of a message charged to its connection, which the judge of the
/// output limit takes: every message a publish delivers is judged where it is
/// charged, one that waits too (ADR-0249 D10). A message that waited enters
/// the output later with no second one. A function that answers it inside an
/// `Option` is `#[must_use]` itself, since the lint reads no `Option`'s
/// inside:
///
/// ```compile_fail,E0423
/// let _ = inf_server::Charged(());
/// ```
#[must_use = "a message charged to its connection is judged"]
#[derive(Debug)]
pub struct Charged(());

/// Renders one message into `out`: the one way to a [`Charged`].
#[inline]
pub(super) fn charge_message(
    out: &mut ReplyBuf,
    proto: Protocol,
    write: impl FnOnce(MessageFrame<'_>),
) -> Charged {
    write(MessageFrame { out, proto });
    // Canary: the receipt is a box, allocated and freed a message.
    #[cfg(inf_canary_reply_push_allocates)]
    drop(core::hint::black_box(Box::new([0u8; 64])));
    Charged(())
}

/// A gather its connection's account has no room for whole: none of its legs
/// ran or was sent, and the receiver it was popped with went back, so it waits
/// for nothing of its own (ADR-0249 D8). Its command is kept, and dispatched
/// again once these wants fit.
#[must_use = "a held command is kept and dispatched again"]
#[derive(Debug, PartialEq, Eq)]
pub(in crate::plane) struct Hold(Wants);

impl Hold {
    pub(super) fn new(wants: Wants) -> Hold {
        Hold(wants)
    }

    pub(in crate::plane) fn wants(self) -> Wants {
        self.0
    }
}

/// The receivers of a command's legs, at most `held` of them out at a time
/// (ADR-0249 D8): with every one out, the oldest leg settles before the next
/// is sent. Read off the grant that was widened for the legs, and moved with
/// them, so a leg's reply lands in a receiver one command was promised:
///
/// ```compile_fail,E0277
/// fn cloned<T: Clone>() {}
/// cloned::<inf_server::LegReceivers>();
/// ```
#[must_use = "legs are sent within their receivers"]
#[derive(Debug)]
pub struct LegReceivers {
    held: u16,
    out: u16,
}

impl LegReceivers {
    /// For legs that answer a count or nothing, one a peer at most, which
    /// hold no receiver.
    pub(in crate::plane) fn acks() -> LegReceivers {
        LegReceivers { held: u16::MAX, out: 0 }
    }

    /// Whether the next leg waits for the oldest one out.
    pub(in crate::plane) fn all_out(&self) -> bool {
        // Canary: beside a gate that grants with no unit, no leg waits for a
        // receiver either: each of the two bounds a fan without the other.
        if cfg!(inf_canary_gate_units_unbounded) {
            return false;
        }
        self.out == self.held
    }

    pub(in crate::plane) fn sent(&mut self) {
        self.out += 1;
    }

    /// One leg out settled: its reply is folded, or stands for its place.
    pub(in crate::plane) fn settled(&mut self) {
        debug_assert!(self.out > 0, "a leg settles once");
        self.out -= 1;
    }

    /// The most legs that stand at once.
    #[cfg(feature = "query")]
    pub(in crate::plane) fn held(&self) -> u32 {
        u32::from(self.held)
    }
}

/// Messages of a connection that wait behind other bytes of its output, in
/// one buffer: behind a streamed reply's open bulk frame, or behind the
/// connection's own `PUBLISH`'s reply. Filled from [`MessageFrame`]s alone, so
/// it enters the output as messages do and holds no reply:
///
/// ```compile_fail,E0423
/// let _ = inf_server::HeldPushes(inf_wire::ReplyStream::new(Vec::new()));
/// ```
#[derive(Debug)]
pub struct HeldPushes(ReplyStream);

impl HeldPushes {
    pub(super) fn new() -> HeldPushes {
        HeldPushes(ReplyStream::new(Vec::new()))
    }

    /// One message, behind those that wait.
    pub(super) fn push(
        &mut self,
        proto: Protocol,
        write: impl FnOnce(MessageFrame<'_>),
    ) -> Charged {
        charge_message(self.0.open(), proto, write)
    }

    pub(super) fn bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn capacity(&self) -> usize {
        self.0.capacity()
    }
}
