//! `inf-runtime` limits: one `const` per bound, with its unit, its owner
//! and what a caller observes when it is crossed (INFINITY_STYLE "Put a
//! limit on everything").

use inf_foundation::bounded::{Cap, CapFill};

/// Timer callbacks a cell's loop begins in one turn (ADR-0154 D3): 64.
/// Owner: [`CellLoop`](crate::CellLoop), which in step 1 begins each with
/// [`TimerSet::begin`](crate::TimerSet::begin), settles it with
/// [`TimerSet::consume`](crate::TimerSet::consume) before the next, and
/// charges each to its turn's Maintenance group; the turn begins at most
/// the lesser of this and that group's budget. Crossing: pace — a timer
/// still due waits for the next turn, which delivers it before any later
/// deadline (the heap's order), and the park decision polls meanwhile;
/// nothing is dropped and no callback begins twice.
pub const TIMER_DELIVERIES_PER_TURN: u32 = 64;

/// The largest block a cell's ring asks the kernel's page allocator for in one piece (ADR-0179
/// A1.1): 32 KiB, order 3 at 4 KiB pages. Above it the kernel calls a block costly and refuses it
/// when its free memory is in small pieces, whatever is free; at or below it the kernel keeps
/// trying, and calls the OOM killer before it refuses. Unit: bytes per block, two a ring. Owner:
/// [`RingEntries::of`](crate::RingEntries::of), the one constructor of a ring's shape. Crossing:
/// the shape does not compile.
pub const RING_BLOCK_MAX: u64 = 32_768;

/// Completions at which the io_uring driver asks whether the kernel cut an enter short (ADR-0276
/// D2): 20, the pieces of deferred work a kernel from 6.13 on runs in an enter that waits for
/// fewer (its `IO_LOCAL_TW_DEFAULT_MAX`). Unit: completions per enter, of requests that an earlier
/// turn submitted. Owner: the io_uring driver's turn. Crossing: at or over it the driver reads the
/// ring's flag, and enters again if work is left. A kernel that runs fewer an enter starts no such
/// enter, and leaves the rest to the next turn.
pub const TASK_WORK_CUT: usize = 20;

/// Completions a turn holds when its driver enters no more only to reap (ADR-0276 D3): 512, so
/// 25 such enters a turn at most, each paid for with [`TASK_WORK_CUT`]. Unit: completions per turn
/// of requests that an earlier turn submitted; a turn's own sends and buffer give-backs are no
/// work it takes on. Owner: the io_uring driver's turn. Crossing: pace, the kernel keeps the rest,
/// in order, for the next turn.
pub const HARVEST_COMPLETIONS_MAX: usize = 512;

/// Received bytes a turn holds when its driver enters no more only to reap (ADR-0276 D3): 1 KiB,
/// which the 40 receives of a turn's own enter pass where a command is over 25 bytes, so requests
/// are harvested only while they are shorter. Each command a turn answers waits for all of it, as
/// does what stands outside the kernel's list: another cell's requests, a due timer. Unit: bytes in
/// provided buffers per turn, whichever turn asked for them. Owner and crossing: as
/// [`HARVEST_COMPLETIONS_MAX`].
pub const HARVEST_BYTES_MAX: usize = 1_024;

/// Lists of the sends in flight, by descriptor (ADR-0168 D3): 4,096, one for each buffer of
/// `infinityd`'s pool, 32 KiB a ring. Unit: lists per ring. Owner: the io_uring driver, whose close
/// walks its descriptor's list for the sends it cancels. Crossing: none is refused; descriptors
/// 4,096 apart share a list, and the close of one reads the other's sends and leaves them.
pub const SEND_LISTS: usize = 4_096;

/// Events one kqueue call takes: 256. Unit: events per call. Owner: the kqueue driver's turn, the
/// development tier's. Crossing: pace, the rest comes with the next call.
pub const KQUEUE_EVENTS_PER_CALL: usize = 256;

/// The longest park a cell loop can be configured with (ADR-0003 A1.2.7): 100 ms. Every park a
/// [`CellLoop`](crate::CellLoop) issues carries a timeout of at most its loop's
/// [`ParkCeiling`](crate::ParkCeiling), and the ceiling is at most this: a wake no doorbell
/// rings — a waker used off its cell's thread — is drained by the iteration that park opens.
/// Owner: [`ParkCeiling::new`](crate::ParkCeiling::new), the ceiling's one constructor.
/// Crossing: a typed refusal — `ParkCeiling::new` answers
/// [`ParkCeilingTooLong`](crate::ParkCeilingTooLong) above it, and `infinityd` refuses a
/// `--park-us` above it at argument parsing, before any cell starts.
pub const PARK_CEILING_MAX: core::time::Duration = core::time::Duration::from_millis(100);

/// Lines that wait for standard error's one writer (`lines`): 1,024, whatever
/// says them: with the one on its way, 1,025 places of 8 bytes and as many slots
/// of 40 in the channel, 49 KB a node. Unit: lines per node. Owner: the queue
/// `lines::start` makes. Crossing: `lines::say` loses the line, which stays in
/// `INFO`'s `stderr_lines_unwritten`; an exit's own line is tried again until
/// its wait ends. No caller waits for room.
pub const LINES_QUEUED_MAX: usize = 1_024;

/// Bytes the queue holds for one line of `lines::say`, its newline in them:
/// 4,096, a pipe's atomic write, so 4 MiB is the most the queue holds. Unit:
/// bytes per line, spare capacity counted. Owner: `lines::say`. Crossing: the
/// line is cut at a character, `…` in the place of the rest. The line of a
/// thread that ends the node, or panics, is not cut: one a dying thread.
pub const LINE_BYTES_MAX: usize = 4_096;

/// Milliseconds an exit waits for one write to standard error that does not
/// return, a full pipe nobody reads: 3,000, past the 2 s the kernel can hold a
/// thread at its return from a write (its group over `memory.high`). That
/// write's bytes are out, and the line behind it is only late. Unit:
/// milliseconds per write. Owner: `lines::end`. Crossing: the line is given up
/// and the exit status kept.
pub const LINE_HELD_MS: u64 = 3_000;

/// Milliseconds of an exit's whole wait past the node's own bound on a stop
/// (ADR-0231 D3). Unit: milliseconds per exit. Owner: `lines::end`. Crossing:
/// the line is given up and the exit status kept.
pub const LINE_WAIT_MS: u64 = 1_000;

/// Milliseconds an exit waits for a line that no write holds, one that is only
/// late: 10,000, five of the 2 s a throttled writer was held. Unit:
/// milliseconds per exit. Owner: `lines::end`, for a fail-stop, a refused boot
/// and the panic hook; a clean stop passes what is left of the node's bound.
/// Crossing: the line is given up and the exit status kept.
pub const LINE_LATE_MS: u64 = 10_000;

/// Milliseconds the writer of the node's lines sleeps at most with none to
/// write: 250, so a line whose thread stopped before its wake is out within an
/// exit's shortest wait ([`LINE_WAIT_MS`]), at four wakes a second a node. Unit:
/// milliseconds per sleep. Owner: the writer `lines::start` spawns. Crossing:
/// it looks at the queue and sleeps again.
pub const LINE_WAKE_MS: u64 = 250;

/// Bytes read of `/proc/self/status` for one sample of the resident size:
/// 16 KiB, on the stack of the thread that samples. Unit: bytes per sample.
/// Owner: `net::process_rss_bytes`. Crossing: a `VmRSS` line past them, behind
/// some thousand supplementary groups, is not read, and the gauge abstains.
#[cfg(target_os = "linux")]
pub(crate) const PROCESS_STATUS_BYTES_MAX: usize = 16 * 1024;

/// Identity pairs one cold-read host issues in its lifetime (ADR-0181 R4): 2^55. Pair `n` is
/// the logical id `2n` and the device id `2n + 1`, each a word index of the 56-bit `TierRead`
/// token payload, so the payload holds 2^55 pairs. Owner: the host's
/// [`PairIssuer`](crate::PairIssuer), which mints one pair at each admitted `enqueue` and never
/// mints a pair twice. Crossing: a typed, permanent refusal — `enqueue` answers
/// [`ColdRefused::IdentityExhausted`](crate::ColdRefused::IdentityExhausted) before any queue,
/// gate or pin changes, every later request is refused alike, and the reads admitted before it
/// still issue and deliver. A namespace drop does not reset the issuer; only a new host does.
pub const COLD_IDENTITY_PAIRS_MAX: u64 = 1 << 55;

/// Member visits one host turn's cold-read delivery makes (ADR-0181 R1): 64, live, cancelled or
/// orphaned members alike. Owner: the turn's [`ColdDeliveryBudget`](crate::ColdDeliveryBudget),
/// which [`ColdTurn::begin`](crate::ColdTurn::begin) alone builds — at a native iteration's first
/// lend, by the reactor, or once a declared turn, by a standalone host — and which every delivery
/// call of the turn shares; each native lend charges what its call spent to the turn's Foreground
/// group. Crossing: pace — the members not yet visited wait for the next turn, which the park
/// decision keeps coming while any is ready; nothing is dropped.
pub const COLD_DELIVERIES_PER_TURN: u32 = 64;

/// Work units one host turn's cold-read preparation spends (ADR-0181 R3): 64, a head inspection
/// one unit and any other candidate two. Owner: the turn's
/// [`ColdPreparationBudget`](crate::ColdPreparationBudget), which
/// [`ColdTurn::begin`](crate::ColdTurn::begin) alone builds, beside the delivery allowance, and
/// which no caller can reset. Crossing: none yet — a turn builds it beside the delivery
/// allowance, and no drain spends it until the budgeted preparation pass, whose crossing is pace,
/// the queued requests not yet inspected waiting for the next turn.
pub const COLD_PREPARATION_WORK_PER_TURN: u32 = 64;

/// Canary: the delivery turn after a receipt's own on which a planted host first visits
/// its last ready member, the exclusive end of the turns it skips (1 to 6), 7: phase 7e's
/// first wait step at its 256 readers, one past its round's bound of ⌈256 / 64⌉ + 2
/// steps. The plant in `cold` and the scenario's assertion
/// read this one const, so a moved delay fails the planted build.
#[cfg(inf_canary_cold_ready_left_seven_turns)]
pub const COLD_READY_LEFT_TURNS: u64 = 7;
/// Canary: the same, 15: the last step of phase 7e's shortest wait, its first step and the
/// held reads' 8 steady steps past the bound.
#[cfg(inf_canary_cold_ready_left_fifteen_turns)]
pub const COLD_READY_LEFT_TURNS: u64 = 15;

/// Task classes one cell's executor registers (ADR-0177 D2): 16. Owner: the
/// executor's layout ([`ExecutorLayout`](crate::ExecutorLayout)), which a cell
/// builds before it serves. A cell's plane registers six; tests and the
/// simulator's assemblies fewer. Crossing: `CapError::Layout` from
/// `ExecutorLayout::class`, before the executor is built, so the cell does
/// not serve.
pub const TASK_CLASSES_MAX: usize = 16;

/// Holders one cell's fabric gate may number (ADR-0177 D4): 2^24, the key's
/// index field. Owner: the fabric gate, whose word adapter is built from its
/// holder slab. Crossing: a typed refusal at boot — a plane whose `H` passes
/// it is `CapError::Layout` before the cell serves.
pub const GATE_HOLDERS_MAX: u32 = 1 << inf_foundation::limits::GATE_KEY_INDEX_BITS;

/// The fabric gate's holder slab (ADR-0177 D4): its ceiling, under which a
/// cell's `H = Σ T_j × W_j + (cells − 1) × d` is derived. Census name
/// `fabric-gate-holders`, filled while serving. Unit: holders per cell.
/// Owner: the fabric gate. Crossing: pace — a send that finds every holder
/// taken parks on the gate's room until one frees (derived never: units bound
/// the waiting holders and the peers' credits the orphans).
pub const GATE_HOLDERS: Cap =
    Cap::entries::<GATE_HOLDERS_MAX>("fabric-gate-holders", CapFill::Serving);

/// The row a keyless wait list's refusal names (ADR-0177 D5): a keyed list built with no map
/// (a node of one cell, whose credit list has no peer) holds no key, so a key given to it is
/// past its cap and its build answers `<row>-full-at-assembly` under this name. Its one entry
/// is the type's minimum, not a bound: nothing reads it, and the refusal keeps the row's name
/// alone. No store is built at this cap and no census row takes it. Unit: keys per list.
/// Owner: `WaitList::keyed`. Crossing: the build's typed refusal, before the cell serves.
pub const WAIT_LIST_KEYLESS: Cap = Cap::entries::<1>("wait-list-keyless", CapFill::Assembly);

/// Routes, and holders, one cell's cold gate may number (ADR-0177 D4): 65,536, the ceiling the
/// cell's own cap is clamped to. Owner: [`ColdReads`](crate::ColdReads), which builds the gate
/// beside its pool. Crossing: none of its own — the cap below is clamped to it, so no namespace
/// is refused for its `COLD-READ-QD`.
pub const COLD_GATE_HOLDERS_MAX: u32 = 1 << 16;

/// The cold gate's routes and holder slab (ADR-0177 D4): one cap for both, the smaller of
/// [`COLD_GATE_HOLDERS_MAX`] and `overflow_cap × (2 + P)`, `P` the pool's buffers (16,896 at the
/// defaults). Census name `cold-gate-holders`, one row for the slab and the map, filled while
/// serving. Unit: routes, and holders, per cell with a tiered namespace. Owner: `ColdReads`.
/// Crossing: a typed refusal — `enqueue` answers
/// [`ColdRefused::QueueFull`](crate::ColdRefused::QueueFull) before the intent is queued, the pin
/// taken or the issuer advanced, counted in `queue_full` and `cold_gate_full`. Derived never
/// while the cap is its product: every queued intent holds one holder, and every other holder is
/// a member's of one of `P` reads of at most `overflow_cap` members.
pub const COLD_GATE_HOLDERS: Cap =
    Cap::entries::<COLD_GATE_HOLDERS_MAX>("cold-gate-holders", CapFill::Serving);

/// A cell's cold gate cap (ADR-0177 D4): `overflow_cap × (2 + P)`, `P` the pool's buffers, clamped
/// to [`COLD_GATE_HOLDERS_MAX`]. Every queued intent of both classes holds one holder, and every
/// other holder is a member's of one of the `P` reads in flight or delivered, each of at most
/// `overflow_cap` members; the clamp refuses no namespace for its read depth.
pub(crate) const fn cold_gate_holders(overflow_cap: usize, buffers: usize) -> Cap {
    let product = (overflow_cap as u64).saturating_mul((buffers as u64).saturating_add(2));
    let holders = if product == 0 {
        1
    } else if product > COLD_GATE_HOLDERS_MAX as u64 {
        COLD_GATE_HOLDERS_MAX
    } else {
        product as u32
    };
    match Cap::derived(&COLD_GATE_HOLDERS, holders) {
        Ok(cap) => cap,
        Err(_) => panic!("the cold gate's cap is clamped to 1..=its ceiling"),
    }
}

#[cfg(test)]
mod tests {
    use super::{COLD_GATE_HOLDERS_MAX, cold_gate_holders};

    /// The cold gate's cap is `overflow_cap × (2 + P)` below its ceiling and the ceiling at and
    /// past it: the default shape, the last read depth under the ceiling, the first at it, the
    /// saturating corner and an empty product.
    #[test]
    fn the_cold_gates_cap_is_its_product_clamped_to_its_ceiling() {
        for (overflow_cap, buffers, holders) in [
            (256, 64, 16_896),
            (508, 127, 65_532),
            (512, 128, COLD_GATE_HOLDERS_MAX),
            (usize::MAX, usize::MAX, COLD_GATE_HOLDERS_MAX),
            (0, 64, 1),
        ] {
            let cap = cold_gate_holders(overflow_cap, buffers);
            assert_eq!(cap.entries_max(), holders, "({overflow_cap}, {buffers})");
        }
    }
}
