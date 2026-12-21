//! A connection's queue (ADR-0229 D7): the commands and replies PARSE left to the pump, in order,
//! capped at the count's mark, with the account of their command bytes, whose mark is the other
//! level that stops a reader.

use inf_foundation::bounded::{CapCensus, CapError, CappedDeque, Reserve, Reserved};

use super::*;
use crate::limits::CONN_QUEUE_BACKING_ENTRIES;

/// A connection queue's entry: a command PARSE deferred to the pump, or a
/// reply PARSE wrote while the pump owed the connection earlier replies (a
/// `-LOADING` refusal, a protocol error), queued so it leaves after them.
pub(in crate::plane) enum Queued {
    Command(OwnedCmd),
    Reply(OwnedReply),
}

impl Queued {
    /// The heap bytes the entry holds.
    pub(in crate::plane) fn mem(&self) -> usize {
        match self {
            Queued::Command(cmd) => cmd.mem(),
            Queued::Reply(reply) => reply.bytes().len(),
        }
    }

    /// Returns the entry's buffer to its pool.
    pub(in crate::plane) fn recycle<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        self,
        shared: &Shared<O, F>,
    ) {
        match self {
            Queued::Command(cmd) => shared.recycle_cmd_buf(cmd.into_buf()),
            Queued::Reply(reply) => shared.recycle_reply_buf(reply.into_bytes()),
        }
    }
}

/// The most a request may ask of the musl size class that serves a queue's
/// backing: 2,340 units of 16 B, less the 4 B the allocator keeps.
const MUSL_CLASS_REQUEST_BYTES_MAX: usize = 2_340 * 16 - 4;

const _: () = assert!(
    MUSL_CLASS_REQUEST_BYTES_MAX / size_of::<Queued>() == CONN_QUEUE_BACKING_ENTRIES,
    "a connection queue's backing fills its musl size class"
);

/// A connection's queue, oldest entry first, with its byte account. Its cap
/// is the count's mark (ADR-0229 D7), its backing reserved at admission, so
/// a queued entry never allocates the queue.
pub(in crate::plane) struct ConnQueue {
    entries: CappedDeque<Queued, Reserve>,
    bytes: QueueBytes,
}

/// A connection's queue account (ADR-0229 D7): the flat bytes of the
/// commands PARSE queued, and of the one its pump took and holds until it
/// executes it or stages its last op. Its two marks stop and resume the
/// reader beside the count's: at `CONN_QUEUE_BYTES_HIGH_WATER` no frame is
/// parsed, and the reader resumes at or under `CONN_QUEUE_BYTES_LOW_WATER`.
/// A queued reply is no command and takes no charge here.
#[derive(Default)]
struct QueueBytes {
    bytes: u64,
}

impl QueueBytes {
    /// Whether an account of `bytes` is at its high water (ADR-0229 D7):
    /// the one reading of the mark, by the reader before each frame.
    fn at_high_water(bytes: u64) -> bool {
        // Canary: the mark is never read, so the count alone stops the
        // reader and PARSE queues frames far past the mark.
        !cfg!(inf_canary_queue_bytes_unmarked)
            && bytes >= crate::limits::CONN_QUEUE_BYTES_HIGH_WATER
    }
}

/// An entry the pump took from its queue: a command it holds, or a reply.
pub(in crate::plane) enum Taken {
    Command(HeldCmd),
    Reply(OwnedReply),
}

/// A command its pump took from the queue: its flat bytes, its charge, stay
/// in the queue's account until [`ConnQueue::release`] takes it back, once
/// the pump executed it or staged its last op, and hands the command back
/// for recycling. Built only by the queue's pop and neither `Copy` nor
/// `Clone`, so its bytes leave the account once, and the charge is the
/// command's own length, never a second word beside it.
#[must_use = "a held command's bytes return to its queue's account"]
pub(in crate::plane) struct HeldCmd {
    cmd: OwnedCmd,
}

impl core::ops::Deref for HeldCmd {
    type Target = OwnedCmd;

    fn deref(&self) -> &OwnedCmd {
        &self.cmd
    }
}

impl ConnQueue {
    /// What an admitted connection's queue reserves: its backing, more than
    /// its cap's entries.
    pub(in crate::plane) const RESERVED_BYTES: usize =
        CONN_QUEUE_BACKING_ENTRIES * size_of::<Queued>();

    /// An admitted connection's queue, empty; an error when the allocator
    /// refuses its backing. An idle queue writes none of it, so its whole
    /// pages go back to the kernel here: any a freed buffer wrote before
    /// would stay resident for the connection's life. An entry faults in the
    /// page it lies on, once.
    pub(in crate::plane) fn build(census: &Rc<CapCensus>) -> Result<ConnQueue, CapError> {
        let cap = crate::limits::CONN_QUEUE;
        let entries =
            CappedDeque::new_unwritten(cap, CONN_QUEUE_BACKING_ENTRIES, census, |slots| {
                // Canary: the reserve keeps the pages the heap left under it.
                if !cfg!(inf_canary_conn_reserve_kept) {
                    inf_alloc::pages::release_pages(slots);
                }
            })?;
        Ok(ConnQueue { entries, bytes: QueueBytes::default() })
    }

    /// Queues `entry`, a command charged its flat bytes. The reader's test
    /// ran before the one frame that made it, or found the queue empty, so
    /// there is room for it. Inlined: a call moves the entry once more.
    #[inline]
    pub(in crate::plane) fn push(&mut self, entry: Queued) {
        let bytes = match &entry {
            Queued::Command(cmd) => cmd.len_bytes(),
            Queued::Reply(_) => 0,
        };
        match self.entries.reserve() {
            Reserved::Slot(slot) => slot.publish(entry),
            Reserved::Full => panic!("conn-queue-full-past-admit: a frame was parsed untested"),
        }
        self.bytes.bytes += bytes;
    }

    /// The oldest entry; a command comes held, its bytes still in the
    /// account while the pump holds it.
    pub(in crate::plane) fn pop_front(&mut self) -> Option<Taken> {
        Some(match self.entries.pop_front()? {
            Queued::Command(cmd) => {
                // Canary: a command the pump takes leaves the account at
                // once, so the reader admits frames while the pump holds it.
                if cfg!(inf_canary_queue_held_uncharged) {
                    self.bytes.bytes -= cmd.len_bytes();
                }
                Taken::Command(HeldCmd { cmd })
            }
            Queued::Reply(reply) => Taken::Reply(reply),
        })
    }

    /// A held command's bytes leave the account, the pump having executed
    /// it or staged its last op; the command returns for recycling.
    pub(in crate::plane) fn release(&mut self, held: HeldCmd) -> OwnedCmd {
        let bytes = if cfg!(inf_canary_queue_held_uncharged) { 0 } else { held.cmd.len_bytes() };
        debug_assert!(self.bytes.bytes >= bytes, "a queue releases what it charged");
        self.bytes.bytes -= bytes;
        held.cmd
    }

    /// The account's bytes: queued commands and the one the pump holds.
    pub(in crate::plane) fn bytes(&self) -> u64 {
        self.bytes.bytes
    }

    /// Whether the queue admits no frame, so its reader stops: the deque's
    /// reservation, dropped at once, or the bytes' high water. A stop on the
    /// count is one crossing of the cap, one on the bytes none.
    pub(in crate::plane) fn at_high_water(&mut self) -> bool {
        matches!(self.entries.reserve(), Reserved::Full)
            || QueueBytes::at_high_water(self.bytes.bytes)
    }

    /// Whether a stopped reader resumes: the count and the bytes each at or
    /// under its low water.
    pub(in crate::plane) fn at_low_water(&self) -> bool {
        // Canary: the count's low water alone resumes a reader.
        self.entries.len() <= CONN_QUEUE_ENTRIES_LOW_WATER
            && (self.bytes.bytes <= crate::limits::CONN_QUEUE_BYTES_LOW_WATER
                || cfg!(inf_canary_reader_resumes_above_low))
    }

    #[cfg(test)]
    pub(in crate::plane) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(in crate::plane) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(in crate::plane) fn iter(&self) -> impl Iterator<Item = &Queued> {
        self.entries.iter()
    }

    /// Takes every entry out, each command's bytes with it; a command the
    /// pump holds stays charged until its release.
    pub(in crate::plane) fn drain(&mut self) -> impl Iterator<Item = Queued> {
        core::iter::from_fn(|| {
            let entry = self.entries.pop_front()?;
            if let Queued::Command(cmd) = &entry {
                self.bytes.bytes -= cmd.len_bytes();
            }
            Some(entry)
        })
    }
}

/// The queue's account (ADR-0229 D7): F1's queue oracle at its owner.
#[cfg(test)]
mod tests {
    use inf_foundation::CellId;

    use super::{CapCensus, ConnQueue, OwnedCmd, Queued};
    use crate::limits::{
        CONN_QUEUE_BYTES_HIGH_WATER, CONN_QUEUE_BYTES_LOW_WATER, CONN_QUEUE_ENTRIES_LOW_WATER,
    };

    fn command(bytes: usize) -> Queued {
        Queued::Command(OwnedCmd::from_staged(vec![0; bytes]))
    }

    fn empty() -> ConnQueue {
        ConnQueue::build(&CapCensus::new(CellId(0)).0).expect("a queue's backing")
    }

    /// A command its pump took stays charged until its release (K29), a
    /// drained command leaves with the drain, and the byte marks stop and
    /// resume the reader beside the count's.
    #[test]
    fn a_held_command_stays_charged_until_its_release() {
        let mut queue = empty();
        let half = usize::try_from(CONN_QUEUE_BYTES_HIGH_WATER / 2).expect("fits");
        [half, half, 8].into_iter().for_each(|bytes| queue.push(command(bytes)));
        assert_eq!(queue.bytes(), CONN_QUEUE_BYTES_HIGH_WATER + 8);
        assert!(queue.at_high_water(), "the bytes' high water stops with three entries");
        let Some(super::Taken::Command(held)) = queue.pop_front() else {
            panic!("a held command");
        };
        assert_eq!(queue.bytes(), CONN_QUEUE_BYTES_HIGH_WATER + 8, "the held command left");
        let drained = queue.drain().count();
        assert_eq!(drained, 2);
        assert_eq!(queue.bytes() as usize, half, "the held command stays charged");
        assert!(!queue.at_low_water(), "a held command keeps the reader stopped");
        let _ = queue.release(held);
        assert_eq!(queue.bytes(), 0);
        assert!(queue.at_low_water());
        queue.push(command(usize::try_from(CONN_QUEUE_BYTES_LOW_WATER).expect("fits")));
        assert!(queue.at_low_water(), "the low water resumes at its value");
    }

    /// What a queued command holds past its flat bytes: a recycled buffer's slack, at most the
    /// pool's buffer (4 KiB), whatever its size, so the count's mark bounds the slack a queue
    /// holds beside its account; and an entry's stride, which the queue's backing is made of.
    #[test]
    fn a_queued_commands_capacity_is_its_bytes_and_a_pool_buffer() {
        assert_eq!(ConnQueue::RESERVED_BYTES, 37_408, "the backing's bytes a connection");
        for recycled in [0, 64, super::CMD_POOL_BUF_CAP] {
            for value in [0, 1, 4_000, 4_096, 5_000, 8_192, 70_000, 1 << 20] {
                let wire = super::wire_rig::frame(&[b"SET", b"k", &vec![b'v'; value]]);
                let mut parser = inf_wire::ConnParser::new(inf_wire::ParserLimits::default());
                let mut feed = parser.feed(&wire);
                let Some(inf_wire::Parsed::Command(argv)) = feed.next() else {
                    panic!("a whole frame");
                };
                let cmd = OwnedCmd::from_argv_into(&argv, Vec::with_capacity(recycled));
                let bytes = cmd.len_bytes() as usize;
                let capacity = cmd.into_buf().capacity();
                let most = (bytes + super::CMD_POOL_BUF_CAP).max(super::CMD_POOL_BUF_CAP);
                assert!(capacity <= most, "{bytes} B on {recycled}: a capacity of {capacity}");
            }
        }
    }

    /// A reader resumes with both the count and the bytes at or under their low waters, at those
    /// values and at neither one past either.
    #[test]
    fn a_reader_resumes_at_both_low_waters_alone() {
        let low = usize::try_from(CONN_QUEUE_BYTES_LOW_WATER).expect("fits");
        let entries = CONN_QUEUE_ENTRIES_LOW_WATER;
        for (count, bytes, resumes) in
            [(entries + 1, 0, false), (1, low + 1, false), (entries, low, true)]
        {
            let mut queue = empty();
            queue.push(command(bytes));
            (1..count).for_each(|_| queue.push(command(0)));
            let read = queue.at_low_water();
            assert_eq!(read, resumes, "resume-low: {count} entries, {bytes} B");
        }
    }
}
