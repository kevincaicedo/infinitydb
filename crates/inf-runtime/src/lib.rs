//! `inf-runtime` — the shard-cell runtime (master plan §5, milestone M0-E2):
//! backend drivers behind one typed contract, the single-threaded cell
//! executor, typed suspension gates, the fixed timer set with its heap,
//! scheduler groups, and the 10-step reactor loop.
//!
//! This is the only crate allowed to name io_uring/kqueue symbols (§3.3).
//! `unsafe` is confined to the modules this root allows — `affinity`, `cold`,
//! `driver`, `executor`, `hold`, `net`, `kqueue`, `uring` and the planted
//! `fence` — and to `signal` and `open_files`, whole-file allows; see `SAFETY.md`.
//!
//! Backends: `UringDriver` (Linux, `--features uring`, the performance
//! tier), [`KqueueDriver`] (macOS, correctness-only dev tier), and the
//! simulator driver implemented in `inf-sim` (M0-S20) against
//! [`BackendDriver`].

// `inf-runtime` is a root `deny(unsafe_code)` (ADR-0121) with the `affinity`,
// `cold`, `driver`, `executor`, `hold`, `net`, `kqueue`, `uring` and planted
// `fence` modules as named `allow`s and `signal` and `open_files` as whole-file
// allows (SAFETY.md); the reactor, scheduler, timer, token, budget and gate modules
// are safe and stay so.
#![deny(unsafe_code)]
// ADR-0144 D1: a production `match` names every variant of its enum.
#![cfg_attr(
    not(test),
    deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)
)]
// One thread writes the node's lines: `inf_runtime::lines`.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

#[allow(unsafe_code)]
mod affinity;
mod budget;
#[allow(unsafe_code)]
mod cold;
#[allow(unsafe_code)]
mod driver;
#[allow(unsafe_code)]
mod executor;
// The planted zero-index tax's fence (`inf_canary_zero_index_tax`): `inf-server`
// keeps its one opt-out module, so the plant's one unsafe call lives here.
#[allow(unsafe_code)]
#[cfg(all(inf_canary_zero_index_tax, target_arch = "x86_64"))]
pub mod fence;
pub mod gate;
pub mod heap;
#[allow(unsafe_code)]
mod hold;
pub mod limits;
pub mod lines;
#[allow(unsafe_code)]
pub mod net;
pub mod open_files;
mod reactor;
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "uring")))]
mod recv_arms;
mod ring;
mod sched;
pub mod signal;
mod timer;
mod token;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod kqueue;
#[cfg(all(target_os = "linux", feature = "uring"))]
#[allow(unsafe_code)]
mod uring;

pub use affinity::unpin_current_thread;
pub use budget::{
    BURST_HORIZON_NS, ClassCap, ClassCounters, ClassSlice, DeviceBudget, DeviceModel,
    FLOOR_DIVISOR, IoClass, Issue, SealPace,
};
pub use cold::{
    ColdDeliveryBudget, ColdDeliveryProgress, ColdDeliveryState, ColdDone, ColdLeak,
    ColdPreparationBudget, ColdReadConfig, ColdReadCounters, ColdReadiness, ColdReads, ColdReceipt,
    ColdRefused, ColdTurn, ColdWait, DeviceId, LifetimeId, LogicalId, PairIssuer, PinKey,
    ReadClass, TierFileId, UnrepresentableRead,
};
pub use driver::{
    AcceptFailure, BackendDriver, Capabilities, Completion, CompletionResult, IoOp, RawFd,
    StableBytes, StableBytesMut, StableName, SubmitStats, Wait, WriteBarrier,
    classify_accept_errno,
};
pub use executor::{
    CellExecutor, ExecutorInitError, ExecutorLayout, ExecutorProgress, Park, PollImmediate,
    TaskAdmission, TaskClass, TaskFactory, TaskId, TaskPermit, Woken, park,
};
pub use gate::{
    Cleanup, Delivery, DropValue, FabricAdmission, FabricGate, GateHold, GateKey, GatePermit,
    GateUnits, GateWait, IoGate, KeyedAdmission, KeyedGate, KeyedPermit, KeyedWait, KeysRefused,
    WaitList, WaitNodes, WaitPool, WaitingView, WatermarkGate, WatermarkSeat, WatermarkWait,
};
pub use hold::{
    CellMemory, EndsOnPanic, FileSystem, HoldsRing, NamedDirectory, OwnerHold, PathNames, Pinned,
    file_system_of, open_directory, open_lock_at,
};
pub use reactor::{
    CellLoop, CellPlane, IterStats, LoopConfig, LoopCx, LoopSeal, ParkCeiling, ParkCeilingTooLong,
};
pub use ring::RingEntries;
pub use sched::{GroupClass, GroupScheduler};
pub use timer::{
    ArmError, Cancelled, Closed, Consumed, OwnerPhase, Reserved, Successor, TIMER_RESOLUTION,
    TimerArm, TimerNotice, TimerOutcome, TimerOwner, TimerSet, Timers,
};
pub use token::{CompletionToken, MAX_SLOT, TokenClass};

#[cfg(target_os = "macos")]
pub use kqueue::KqueueDriver;
#[cfg(all(target_os = "linux", feature = "uring"))]
pub use uring::{RingMode, SetupFlags, SubmitPolicy, UringConfig, UringDriver};

#[cfg(test)]
#[path = "../../../tests/build_profile.rs"]
mod build_profile;
