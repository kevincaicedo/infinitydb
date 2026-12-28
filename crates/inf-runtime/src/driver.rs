//! `BackendDriver` — the one typed contract for submission/completion
//! batches (milestone M0-S04, frozen at M0 exit per §3.2).
//!
//! Three implementations stay swappable behind it: `UringDriver` (Linux,
//! `--features uring`), [`KqueueDriver`](crate::KqueueDriver) (macOS dev
//! tier), and the simulator driver (`inf-sim`, M0-S20). The contract is
//! completion-shaped even on readiness backends: kqueue performs the syscall
//! at readiness and delivers the result as a completion, so cell code never
//! forks on backend.
//!
//! Buffer discipline (the Vortex lifecycle proof, carried): every
//! [`BufferId`] handed out by a completion is owned by the consumer until
//! released back to the pool; every buffer held by a failed or cancelled op
//! is returned in its terminal completion. `BufferPool::reconcile()` must
//! hold after any op storm.

use std::ffi::{CStr, c_char};
use std::io;
use std::time::Duration;

use inf_alloc::{AlignedPool, BufferId, BufferPool};
use inf_foundation::{DirFd, FileOffset, TierIoMode};

use crate::token::CompletionToken;

/// Raw platform fd. Cell code treats it as an opaque handle; only drivers
/// perform syscalls on it.
pub type RawFd = std::os::fd::RawFd;

/// A byte range whose stability outlives the borrow it was made from — the
/// handoff shape for log-frame writes (M2-S05, ADR-0013 D1). The staging
/// ring's `FrameLease` is the canonical stability proof: the sealed frame
/// buffer never reallocates and is not reset until the write's terminal
/// completion releases the lease.
#[derive(Copy, Clone, Debug)]
pub struct StableBytes {
    ptr: *const u8,
    len: u32,
}

impl StableBytes {
    /// Capture `bytes` for a driver op that outlives this borrow.
    ///
    /// # Safety
    /// The caller must guarantee the bytes stay live, at this address, and
    /// unmodified until the op carrying them reaches its **terminal**
    /// completion (`LogWritten` or `Error`). Holding a staging `FrameLease`
    /// until that completion satisfies this.
    #[must_use]
    pub unsafe fn new(bytes: &[u8]) -> StableBytes {
        StableBytes {
            ptr: bytes.as_ptr(),
            len: u32::try_from(bytes.len()).expect("stable byte range fits u32"),
        }
    }

    #[must_use]
    pub fn len(&self) -> u32 {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Address for the backend syscall/SQE. Public because out-of-crate
    /// drivers (the `inf-sim` disk, test drivers) execute the op too;
    /// dereferencing is sound only under the constructor's contract.
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr
    }
}

/// A writable byte range whose stability outlives the borrow it was made
/// from — the handoff shape for cold-tier reads (M4-S04). The canonical
/// stability proof is an `inf-alloc` aligned-pool lease: the buffer's
/// address is stable for the pool's lifetime and the lease is released
/// only after the op's terminal completion (`TierRead` or `Error`).
#[derive(Copy, Clone, Debug)]
pub struct StableBytesMut {
    ptr: *mut u8,
    len: u32,
}

impl StableBytesMut {
    /// Capture `bytes` as a read target for a driver op that outlives
    /// this borrow.
    ///
    /// # Safety
    /// The caller must guarantee the bytes stay live, at this address,
    /// and **unaliased** (no other reader or writer touches them) until
    /// the op carrying them reaches its terminal completion. Holding an
    /// aligned-pool lease until that completion — and not reading the
    /// buffer until it arrives — satisfies this.
    #[must_use]
    pub unsafe fn new(bytes: &mut [u8]) -> StableBytesMut {
        StableBytesMut {
            ptr: bytes.as_mut_ptr(),
            len: u32::try_from(bytes.len()).expect("stable byte range fits u32"),
        }
    }

    #[must_use]
    pub fn len(&self) -> u32 {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Address for the backend syscall/SQE (see [`StableBytes::as_ptr`]).
    #[must_use]
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.ptr
    }
}

/// A file's name whose stability outlives the borrow it was made from: what an
/// open or a create carries to the kernel, relative to its directory. The
/// canonical stability proof is the asker's own slot, which holds the name's
/// bytes and is not reused before the op's one completion (ADR-0242 D7).
#[derive(Copy, Clone, Debug)]
pub struct StableName {
    ptr: *const c_char,
    /// Bytes before the NUL.
    len: usize,
}

impl StableName {
    /// Capture `name` for a driver op that outlives this borrow.
    ///
    /// # Safety
    /// The caller must guarantee the bytes, their NUL included, stay live, at
    /// this address and unmodified until the op carrying them reaches its
    /// **terminal** completion (`TierOpened` or `Error`), a cancelled asker
    /// included.
    #[must_use]
    pub unsafe fn new(name: &CStr) -> StableName {
        StableName { ptr: name.as_ptr(), len: name.count_bytes() }
    }

    /// The name's length, its NUL not counted.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The NUL-terminated name for the backend's call (see
    /// [`StableBytes::as_ptr`]).
    #[must_use]
    pub fn as_ptr(&self) -> *const c_char {
        self.ptr
    }
}

/// The durability contract riding one [`IoOp::LogWrite`] (M4.5-S34,
/// ADR-0086 D1). One frame, one barrier: the state "write-through *and* a
/// linked fsync" is unrepresentable.
#[derive(Copy, Clone, Debug)]
pub enum WriteBarrier {
    /// No barrier: `LogWritten` means the bytes reached the fd — the page
    /// cache on a buffered fd, the device's volatile cache on `O_DIRECT`.
    /// Never durable; a later `Fdatasync` covers them.
    None,
    /// Write-through (`RWF_DSYNC` on an `O_DIRECT` fd — the FUA class):
    /// `LogWritten` is delivered only once the bytes are on stable media.
    /// The durability fact for this frame; no `Synced` follows. Fallback
    /// tiers (kqueue) execute it as write + `F_FULLFSYNC` — same promise,
    /// FLUSH-class cost (the correctness tier, ADR-0086 D1).
    WriteThrough,
    /// Linked fdatasync (the FLUSH class, ADR-0013 D1): `Synced` on
    /// `fsync_token` is the durability fact; `LogWritten` on the write's
    /// own token is the staging lease's release point only.
    LinkedFsync { fsync_token: CompletionToken },
}

impl WriteBarrier {
    /// The linked sync's token, when the barrier is one.
    #[must_use]
    pub fn fsync_token(self) -> Option<CompletionToken> {
        match self {
            WriteBarrier::LinkedFsync { fsync_token } => Some(fsync_token),
            WriteBarrier::None | WriteBarrier::WriteThrough => None,
        }
    }
}

/// Operations a cell may queue. `push` never performs a syscall — everything
/// goes out in the single `submit_and_reap` per loop iteration (L3).
#[derive(Debug)]
pub enum IoOp {
    /// Arm accepting on a listening socket. Multishot where the backend
    /// supports it (one arm yields `Accepted` completions until disarmed or
    /// terminal error); re-armed internally otherwise. The same token rides
    /// on every resulting completion. An `accept(2)` failure is classified
    /// by [`classify_accept_errno`] on every backend (F-L11-02/F-L11-06):
    /// a transient one never surfaces; an exhaustion or broken-listener
    /// one is delivered as ONE `Error` and the arm is **parked** — the
    /// driver never re-arms into a persistent failure (the L3 spin). A
    /// parked arm resumes on a later `AcceptArm` for the same listener
    /// (idempotent while armed), and an exhaustion-parked arm also resumes
    /// on its own once any `Close` on this driver returns an fd.
    AcceptArm { listener: RawFd, token: CompletionToken },
    /// Arm receiving on a connection. The DRIVER leases recv buffers from
    /// the pool and delivers them in completions; the consumer owns each
    /// delivered buffer and must `release` it. Multishot where supported.
    /// One receive an arm (ADR-0179 D3): over a live one nothing is issued,
    /// and a consumer arms again with the token it armed with, for which of
    /// two would be carried is the backend's own.
    RecvArm { fd: RawFd, token: CompletionToken },
    /// Backpressure seam: stop reading this connection (fabric credits
    /// exhausted, M0-S09). Level semantics — a later `RecvArm` re-arms.
    RecvDisarm { fd: RawFd },
    /// Write exactly `len` bytes from `buf`. Completes only when all bytes
    /// are written or a terminal error occurs. The caller leased the buffer;
    /// ownership returns in the completion (`Sent` or `Error`).
    Send { fd: RawFd, buf: BufferId, len: u32, token: CompletionToken },
    /// Close the fd. Pending sends on it complete with `Error(ECANCELED)`
    /// (returning their buffers) before `Closed` is delivered — a send
    /// short-written when the close is queued included: its remainder is
    /// never sent, the fd number may already be the next connection's
    /// (F-L11-01). Exactly one `Closed` per `Close`, whatever the kernel
    /// does with the number in between.
    /// It reaches no operation of a file or of a directory, and `Closed`
    /// waits for none: their consumer closes the descriptor after its last
    /// one ended, for the kernel may look the number up late.
    Close { fd: RawFd, token: CompletionToken },
    /// Positional write of one sealed log frame (M2-S05, ADR-0013). Short
    /// writes are resubmitted internally: `LogWritten` means ALL bytes hit
    /// the fd — what that promises about durability is the
    /// [`WriteBarrier`] the op carries (M4.5-S34, ADR-0086 D1). Under
    /// `LinkedFsync`, an fdatasync is chained after the write —
    /// `IOSQE_IO_LINK` on io_uring (ordering enforced in-kernel), issued
    /// after the write's completion on fallback tiers. The chained sync's
    /// `Synced` is delivered only once every byte of THIS write is both
    /// written and covered (a sync that raced a short write is superseded
    /// internally); a failed write cancels it (`Error{ECANCELED}` on the
    /// fsync token — never a sync-past-failed-write). A short
    /// `WriteThrough` write re-arms its remainder write-through, so
    /// `LogWritten` never names a partially durable frame.
    LogWrite {
        fd: RawFd,
        /// The frame's position: a `FileOffset`, so the op's span end is
        /// at most `i64::MAX`, never the kernel's `−1` (ADR-0167 D1).
        offset: FileOffset,
        data: StableBytes,
        token: CompletionToken,
        barrier: WriteBarrier,
    },
    /// Standalone fdatasync-class barrier (everysec tick, segment seal —
    /// M2-S05). `Synced` on completion is the durability fact (L2).
    Fdatasync { fd: RawFd, token: CompletionToken },
    /// Positional cold-tier file read of exactly `buf.len()` bytes
    /// (M4-S04). Short reads are resubmitted internally: `TierRead` means
    /// the buffer is FULL. The issuing command holds the buffer's
    /// aligned-pool lease across its suspension (the lease id is plain
    /// data, not a borrow — the M0 custody rule) and releases it after
    /// the terminal completion, on success and on `Error` alike; no
    /// `BufferId` rides the completion because the recv pool is not
    /// involved. A read past EOF that cannot fill the buffer completes
    /// `Error{EIO}` — tier reads are always within the flushed range, so
    /// a short file is corruption, not a condition. The position is a
    /// `FileOffset`, like `LogWrite`'s (ADR-0167 D1).
    TierRead { fd: RawFd, offset: FileOffset, buf: StableBytesMut, token: CompletionToken },
    /// Open a sealed tier file for reading: `name` in the directory open on
    /// `dir`, in the file's `mode` (ADR-0242 D7). `TierOpened` hands over the
    /// descriptor, which its consumer ends with one [`Close`](Self::Close);
    /// `Error` hands over none. `Direct` asks for `O_DIRECT` and reports no
    /// refusal the kernel kept to itself: that the mode is real is the
    /// consumer's check (ADR-0054 D3). `dir` stays open until the completion.
    /// A loop released with one in flight never reaps it: what it opens then
    /// ends with the process.
    TierOpen { dir: DirFd, name: StableName, mode: TierIoMode, token: CompletionToken },
    /// Create a tier file that must not exist and open it to write and read
    /// (ADR-0255 D7), its `dir`, `name` and `mode` as [`TierOpen`](Self::TierOpen)'s,
    /// its answer and its descriptor's end too. Nothing it makes is durable:
    /// the bytes wait for a barrier on the descriptor, the name for a
    /// [`DirSync`](Self::DirSync) pushed after `TierOpened` was reaped. An
    /// `Error` does not say that no name was left: a file system that refuses
    /// `O_DIRECT` makes the name first, so whoever chose the name unlinks it.
    TierCreate { dir: DirFd, name: StableName, mode: TierIoMode, token: CompletionToken },
    /// Full sync of the directory open on `fd` (ADR-0255 D7): `Synced` makes
    /// durable every name made in it whose completion was reaped before this
    /// op was pushed, and says nothing of a later one. After an `Error` no
    /// later sync proves a name that was not durable then (ADR-0255 D8).
    /// The one operation that makes a name durable: `fsync(2)` promises an
    /// entry for a full sync of its directory alone, and a [`DirFd`] fits no
    /// [`Fdatasync`](Self::Fdatasync).
    ///
    /// ```compile_fail
    /// use inf_foundation::DirFd;
    /// use inf_runtime::{CompletionToken, IoOp, TokenClass};
    /// let token = CompletionToken::new(TokenClass::Fsync, 0, 0);
    /// let _ = IoOp::Fdatasync { fd: DirFd::new(3), token };
    /// ```
    DirSync { fd: DirFd, token: CompletionToken },
}

/// How every backend treats an `accept(2)` failure — one table, so the
/// kqueue dev tier and io_uring cannot disagree on which failures are
/// conditions and which are errors (F-L11-06), and no tier re-arms into a
/// failure that will repeat on the next submit (F-L11-02).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AcceptFailure {
    /// Routine on any listener (the peer aborted before we accepted, a
    /// signal, a pending network error the kernel hands over on the new
    /// socket — `accept(2)` says treat these like `EAGAIN`): the arm stays
    /// up and nothing is delivered.
    Transient,
    /// Descriptor or memory exhaustion (`EMFILE`, `ENFILE`, `ENOBUFS`,
    /// `ENOMEM`): an operating condition at `maxclients`, not a bug. One
    /// `Error` is delivered and the arm is parked until an fd returns
    /// (`Close`) or the consumer re-arms.
    Exhausted,
    /// The listener itself is unusable (`EBADF`, `EINVAL`, `ENOTSOCK`,
    /// `EOPNOTSUPP`, `EFAULT`, anything unknown): one `Error`, the arm is
    /// parked, and only an explicit `AcceptArm` tries again.
    Broken,
}

/// The accept-failure table (see [`AcceptFailure`]). `errno` is positive.
#[must_use]
pub fn classify_accept_errno(errno: i32) -> AcceptFailure {
    match errno {
        libc::EAGAIN
        | libc::EINTR
        | libc::ECONNABORTED
        | libc::EPROTO
        | libc::EPERM
        | libc::ENETDOWN
        | libc::ENETUNREACH
        | libc::EHOSTDOWN
        | libc::EHOSTUNREACH
        | libc::ENOPROTOOPT
        | libc::ETIMEDOUT => AcceptFailure::Transient,
        #[cfg(target_os = "linux")]
        libc::ENONET => AcceptFailure::Transient,
        libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM => AcceptFailure::Exhausted,
        _ => AcceptFailure::Broken,
    }
}

/// One reaped completion: the token that was armed plus the outcome.
#[derive(Debug)]
pub struct Completion {
    pub token: CompletionToken,
    pub result: CompletionResult,
}

#[derive(Debug)]
pub enum CompletionResult {
    /// A new connection. The fd is non-blocking and owned by the consumer.
    Accepted {
        fd: RawFd,
    },
    /// `len == 0` ⇒ peer closed (EOF). The buffer is owned by the consumer
    /// in both cases and must be released.
    Recv {
        buf: BufferId,
        len: u32,
    },
    /// The pool was dry when data arrived: recv on this fd is paused and
    /// will resume automatically once buffers return to the pool. No buffer
    /// changes hands. (Bounded-everything: pool exhaustion is backpressure.)
    RecvDropped,
    /// All bytes written; the buffer returns to the consumer.
    Sent {
        buf: BufferId,
    },
    /// Every byte of a `LogWrite` reached the fd. Under
    /// [`WriteBarrier::None`]/[`WriteBarrier::LinkedFsync`] that is the
    /// page cache (NOT durable) — the staging lease's release point, never
    /// an ack point. Under [`WriteBarrier::WriteThrough`] it is the frame's
    /// durability fact (ADR-0086 D2): the consumer completes the frame's
    /// write-through ledger ticket here.
    LogWritten,
    /// An fdatasync completed: everything it covers is durable. The ONLY
    /// event that may advance the durability watermark (§8.2, ADR-0013).
    Synced,
    /// A `TierRead` filled its whole buffer (M4-S04). The issuing command
    /// resumes, **re-resolves the address**, and only then deserializes —
    /// never a pre-suspension pointer (the M0 custody rule).
    TierRead,
    /// A `TierOpen` or a `TierCreate` ended with this descriptor, which is the
    /// consumer's: the token's class says which, and one `Close` ends it.
    TierOpened {
        fd: RawFd,
    },
    Closed,
    /// Terminal failure. Any buffer the op still held ALWAYS comes back
    /// here, and only a `Send` holds one: a receive that fails returns its
    /// buffer to the pool itself. `None` means no consumer-owned buffer was
    /// involved.
    Error {
        errno: i32,
        buf: Option<BufferId>,
    },
}

/// How long `submit_and_reap` may block waiting for completions.
#[derive(Copy, Clone, Debug)]
pub enum Wait {
    /// Submit + harvest whatever is ready; never block (spin phase).
    Poll,
    /// Park until a completion or the timeout (next timer deadline) —
    /// `None` parks indefinitely.
    Park { timeout: Option<Duration> },
}

/// Boot-time feature probe, logged at startup and attached to gate reports
/// (a gate run on a degraded backend is a disposition note, not a pass).
#[derive(Copy, Clone, Debug)]
pub struct Capabilities {
    pub backend: &'static str,
    /// One accept arm yields completions until disarmed (vs internal re-arm).
    pub multishot_accept: bool,
    /// One recv arm yields completions until disarmed.
    pub multishot_recv: bool,
    /// Kernel-side provided-buffer pool (io_uring `ProvideBuffers`).
    pub provided_buffers: bool,
    /// Buffers pre-registered with the kernel (`register_buffers`).
    pub fixed_buffers: bool,
    /// `IORING_SETUP_SINGLE_ISSUER` accepted.
    pub single_issuer: bool,
    /// `IORING_SETUP_DEFER_TASKRUN` accepted.
    pub defer_taskrun: bool,
    /// This backend is measured for performance gates. The kqueue dev tier
    /// is correctness-only and must never appear in a gate artifact.
    pub performance_tier: bool,
}

/// Per-`submit_and_reap` batching stats, feeding the frozen tripwire
/// counters `sqes_per_submit` / `cqes_per_reap` (M0-S19).
#[derive(Copy, Clone, Debug, Default)]
pub struct SubmitStats {
    /// Syscalls made by the last `submit_and_reap` (uring target: 1, and
    /// `harvests` more).
    pub syscalls: u64,
    /// SQEs (or readiness ops) carried by the last submit.
    pub sqes: u64,
    /// Completions harvested by the last reap.
    pub cqes: u64,
    /// Of `syscalls`, the entries past the call's own made only to reap:
    /// they submit nothing, so the L3 ratio leaves them out (ADR-0007
    /// A1.2). Zero on every backend but io_uring.
    pub harvests: u64,
}

/// The submission/completion contract (frozen at M0 exit).
///
/// Single-threaded by design (L1): a driver instance belongs to exactly one
/// cell thread. Nothing here is `Send`.
pub trait BackendDriver {
    /// Queue an op. No syscall happens here.
    fn push(&mut self, op: IoOp);

    /// Flush everything queued and harvest completions — one backend entry
    /// for all queued submissions and their reap (L3); on io_uring further
    /// entries that only reap, within
    /// [`HARVEST_COMPLETIONS_MAX`](crate::limits::HARVEST_COMPLETIONS_MAX) and
    /// [`HARVEST_BYTES_MAX`](crate::limits::HARVEST_BYTES_MAX) (ADR-0007 A1).
    /// Returns the number of completions appended to `out`.
    ///
    /// # Errors
    /// Only backend-fatal conditions (e.g. the ring/queue itself failed)
    /// surface as `Err`; per-op failures are `CompletionResult::Error`
    /// completions so buffer ownership always unwinds through the pool.
    fn submit_and_reap(
        &mut self,
        pool: &mut BufferPool,
        wait: Wait,
        out: &mut Vec<Completion>,
    ) -> io::Result<usize>;

    /// Register the pool's buffers with the backend (fixed/provided buffers
    /// on io_uring; a no-op on readiness backends).
    ///
    /// # Errors
    /// Backend-fatal registration failures only; probe-driven fallbacks
    /// (e.g. no provided-buffer support) degrade silently into
    /// [`Capabilities`] instead of erroring.
    fn register_pool(&mut self, pool: &mut BufferPool) -> io::Result<()>;

    /// Register the cold-read aligned pool with the backend (M4-S08,
    /// extending the frozen contract under the M2 discipline — recorded
    /// in `interfaces-m0.md`): on io_uring the pool's buffers become the
    /// ring's registered-buffer table and `TierRead` ops on them upgrade
    /// to the fixed-buffer read opcode transparently; readiness and sim
    /// backends no-op (their `TierRead` path is already positional).
    /// Call once at cell boot, after [`register_pool`](Self::register_pool);
    /// registration failure degrades [`Capabilities::fixed_buffers`]
    /// rather than failing boot (plain reads remain correct).
    ///
    /// # Errors
    /// Backend-fatal conditions only.
    fn register_tier_pool(&mut self, pool: &mut AlignedPool) -> io::Result<()> {
        let _ = pool;
        Ok(())
    }

    /// The boot-time feature probe result.
    fn capabilities(&self) -> Capabilities;

    /// Batching stats for the most recent `submit_and_reap`.
    fn submit_stats(&self) -> SubmitStats;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A captured name counts its bytes without the NUL and points at them, the
    /// NUL after them, as the kernel reads it; an empty one is empty.
    #[test]
    fn a_stable_name_points_at_its_bytes_and_their_nul() {
        for (name, len) in [(c"blob-000001.iblob", 17), (c"a", 1), (c"", 0)] {
            let owned = name.to_owned();
            // SAFETY: `owned` outlives every use of `captured` below.
            let captured = unsafe { StableName::new(&owned) };
            assert_eq!(captured.len(), len);
            assert_eq!(captured.is_empty(), len == 0);
            // SAFETY: the pointer is `owned`'s, live and NUL-terminated.
            assert_eq!(unsafe { CStr::from_ptr(captured.as_ptr()) }, name);
        }
    }
}
