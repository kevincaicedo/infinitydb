# M0 Interface Freeze

Authoritative Rust signatures for the cross-crate seams frozen at M0 exit.
Changing one of these after M0 requires an ADR.
Implementations may add private detail and additional inherent methods, but
the shapes below are the contract that `inf-server`, `inf-sim`, and `inf-bench`
are built against.

Conventions: edition 2024, `#![forbid(unsafe_code)]` at every
`src/lib.rs`, `src/main.rs` and `src/bin/*.rs` root of the workspace's
packages except eight, which `deny` it and allow it in named modules: the
leaf crates `inf-simd`, `inf-alloc`, `inf-fabric` (ring internals) and
`inf-runtime` (the uring/kqueue backends and its `affinity`, `cold`,
`driver`, `executor`, `net` and `signal` modules), and the module-scoped
regions of `inf-doc`, `inf-server`, `inf-probe` and `inf-sim`; build
scripts, fuzz targets, integration tests and benchmarks are crate roots of
their own, which carry neither. No `dyn` on hot paths; generics stay
monomorphized.
Time and randomness are always injected (`inf_foundation::time`, L7).

---

## 1. `inf-foundation` (implemented — the code is the spec)

```rust
pub struct CellId(u16);                    // + as_usize(), Display
pub struct KeySlot(/* private */);         // invariant: 0..16384, checked constructor
pub const SLOT_COUNT: u16 = 16384;

pub mod time {
    pub struct Nanos(pub u64);             // monotonic, ord, arithmetic helpers
    pub trait Clock { fn now(&self) -> Nanos; }
    pub struct StdClock;                   // Instant-based
    pub struct VirtualClock;               // Cell<u64>; set/advance — sim & tests
}
pub mod rng {
    pub trait Entropy { fn next_u64(&mut self) -> u64; }
    pub struct SplitMix64;                 // seeded, deterministic
}
pub fn hash64(data: &[u8], seed: u64) -> u64;      // wyhash-style digest, stable — NOT the key hash (ADR-0232)
pub struct KeyHasher;                              // SipHash-1-3 under a per-data-directory secret: `hash(&self, key)` — the index hash (ADR-0232); `derive(&self, domain)` — a key for one table (ADR-0238 D5.1)
pub struct HashedKey<'k>;                          // a key with its hash: `KeyHasher::hashed(&self, key)` hashes the bytes; `rejoin(&self, key, KeyHash)` takes the hash kept of a copy of them, which a debug build checks
pub fn siphash13(k0: u64, k1: u64, data: &[u8]) -> u64;
pub fn crc16(data: &[u8]) -> u16;                  // XMODEM, Redis Cluster vectors
pub fn hashtag(key: &[u8]) -> &[u8];               // Redis Cluster {tag} rule
pub mod varint { encode_u64 / decode_u64 }
pub struct LogHistogram;                   // record(u64) / percentile(f64) / max / count
pub struct CachePadded<T>(pub T);          // #[repr(align(128))]
pub struct LocalCounter;                   // Cell<u64>: no atomics (L1)
pub mod tripwire { /* frozen counter names */ }
```

> **ADR-0232 (2026-12-09):** keyed key hashing, restating ADR-0094 whole.
> `KeyHasher` is the key hash, SipHash-1-3 under the data directory's
> 128-bit secret, and every table a client can fill is placed by it;
> `hash64` is the digest and places nothing. No signature of this block
> changes; its two comments name ADR-0232.

> **ADR-0239 (2026-12-11):** the JSONPath program cache, one a cell, hashes a path's text with SipHash-1-3 under a key derived from the node's secret for that cache alone, so its buckets share no bits with key placement or the statement cache.
> It refuses a text over the namespace's path limit before it looks it up or hashes it.

## 2. `inf-alloc` (implemented — the code is the spec)

```rust
// Buffer pool (wire buffers, registered with the backend).
// Fixed capacity; buffer addresses are stable for the pool's lifetime
// (io_uring fixed-buffer registration relies on this).
pub struct BufferPool;
pub struct BufferId(/* private u32 */);
pub enum LeaseKind { Recv, Send }
impl BufferPool {
    pub fn new(count: usize, buf_size: usize) -> Self;
    pub fn try_lease(&mut self, kind: LeaseKind) -> Option<BufferId>;
    pub fn release(&mut self, id: BufferId);          // panics on double-release
                                                      // and on a send in flight
    pub fn bytes(&self, id: BufferId) -> &[u8];
    pub fn bytes_mut(&mut self, id: BufferId) -> &mut [u8];
    pub fn buf_size(&self) -> usize;  pub fn leased(&self) -> usize;
    pub fn reconcile(&self) -> Result<(), LeaseLeak>; // CONSUMER-leak test hook

    // 2026-06-11 extension (recorded deviation; first live uring run):
    // a third custody state for kernel provided-buffer rings. Staged
    // buffers are neither free nor consumer-leased; reconcile() ignores
    // them (a live provided group legitimately holds custody). The uring
    // driver stages at most HALF the pool — staging everything starved
    // the send path (deadlock by buffer exhaustion, found by the
    // conformance suite on Linux).
    pub fn try_stage(&mut self) -> Option<BufferId>;   // Free → Staged
    pub fn promote_staged(&mut self, id: BufferId);    // Staged → Leased(Recv)
    pub fn unstage(&mut self, id: BufferId);           // Staged → Free
    pub fn staged(&self) -> usize;  pub fn available(&self) -> usize;

    // Send custody (ADR-0249 D4): a send buffer handed to the driver is
    // InFlight until its op completes, so no release frees bytes the
    // kernel may still read. Leased(Send) → InFlight → Leased(Send);
    // every other pair panics.
    pub fn submit_send(&mut self, id: BufferId);       // Leased(Send) → InFlight
    pub fn complete_send(&mut self, id: BufferId);     // InFlight → Leased(Send)
}

// ADR-0161 replaces allocating Arena::new with checked, fallible
// preparation. The signature below is the implemented shape; the
// replacement is not built.
// Record arena (M0-S13): size-class slabs over anonymous-mmap chunks.
// Classes: 16..=256 in 8 B steps, then ×1.25 geometric to chunk_size/4;
// larger allocations get dedicated page-rounded mappings (unmap on free).
// ArenaAddr packs {chunk:27, offset:21} = the 48-bit `addr` the index
// slot stores. Bump-within-chunk + intrusive free lists keep untouched
// pages uncommitted. `resize_in_place` covers same-class grow AND shrink.
pub struct Arena;
pub struct ArenaAddr(/* private u48 */);   // to_raw()/from_raw()
pub struct ArenaConfig { pub chunk_size: usize, pub max_resident: Option<usize> }
impl Arena {
    pub fn new(config: ArenaConfig) -> Self;
    pub fn alloc(&mut self, len: usize) -> Option<ArenaAddr>;   // None = budget exhausted
    pub fn free(&mut self, addr: ArenaAddr, len: usize);
    pub fn resize_in_place(&mut self, addr: ArenaAddr, old: usize, new: usize) -> bool;
    pub fn bytes(&self, addr: ArenaAddr, len: usize) -> &[u8];
    pub fn bytes_mut(&mut self, addr: ArenaAddr, len: usize) -> &mut [u8];
    pub fn report(&self) -> ArenaReport;   // live/slack/resident bytes, live_allocs — byte-exact
}
```

## 3. `inf-runtime` — backend driver + executor + loop (implemented core; pending changes marked)

> **Accepted 2026-09-22, implementation open — ADR-0149:** reserved
> executor and gate capacity replaces the executor/gate part of the
> implemented sketch below. Fallible boot construction yields fixed task
> classes; `reserve(class)` returns an exclusive permit whose
> `poll_immediate`/`spawn_local` methods accept a factory only after
> admission. Ready publishes no runnable task; retained waker headers
> still own capacity. `run_ready` returns `ExecutorProgress {
> tasks_polled, slots_reclaimed }`, charging both against the slice
> budget. `live_tasks` alone is not a leak proof. `KeyedGate<K, V,
> Cleanup>` reserves routing and holder capacity before request
> publication; completed values retain their payload ownership.
> `IoGate<Cleanup>` keeps its name with an explicit terminal-cleanup
> policy. Admission: `reserve` answers Granted, Full, Closed, identity
> exhaustion or a foreign class; no refusal owns the future or its
> factory, and a producer reserves before it dequeues work or causes an
> effect. Transitions: a class slot is Free, Reserved, Active or Retired;
> a completed future is dropped once, and its slot returns only when no
> external waker remains (Reserved + Active + Retired ≤ the class's
> slots). Failure: a construction refusal releases partial backing and
> takes part in the all-cells boot barrier, and task-identity exhaustion
> is a typed refusal before any effect, never a wrap (ADR-0149 D1–D3). The
> executor's replacement is built as the ADR-0177 note below amends it
> (an erased class id, no `Closed`): `run_ready` returns
> `ExecutorProgress`, the tasks polled and the slots reclaimed apart, each
> entry charged against the slice budget, so their sum is at most it. The
> gate part is built as the same note amends it; `IoGate` takes no
> cleanup parameter: its fixed cleanup is the default, `DropValue`.

> **Accepted 2026-09-22, implementation open — ADR-0151:** fixed storage
> and bounded cell maps narrows `KeyedGate` keys to the runtime's sealed,
> exact fixed-width adapter and `WaitList` keys to the foundation's sealed
> key domain. Fabric and I/O gates retain their current key types and
> every identity bit. Admission, terminal cleanup and the 5 ns executor
> gate are unchanged. A key is a sealed, fixed-width exact representation
> (an integer of at most 128 bits, a pair of `u64`s, the unit key or a
> foundation ID with an exact integer form), compared with constant work
> and never through a caller's `Hash` or comparison. A map answers
> `Occupied`, `Vacant` or `Full`, and a vacant slot fixes the key and
> every tree position before the payload is built (ADR-0151 D1, D2).
> Built: both key bounds are sealed. A keyed gate's key is a `GateKey`
> (`u64`, `CompletionToken` or the cold gate's `LogicalId`, each routed by
> its exact word), and a wait list's is a `ListKey`, bounded by the
> foundation's sealed `ExactKey`; no crate outside the runtime implements
> either.

> **Accepted 2026-10-19, built — ADR-0177:** the executor
> and the gates, as this decision rebuilds them, change the ADR-0149
> note above and, for the fabric gate only, what the ADR-0151 note says
> of gate keys. A task class is an erased `TaskClass` id from
> `ExecutorLayout::class(&factory, cap)`; `reserve(class)` answers
> Granted, Full, Exhausted or Foreign, and no Closed.
> `CellExecutor::wake(TaskId)` and the leaf future `park()` are added.
> `FabricGate<V, Cleanup>` has one limit and mints its key:
> `reserve(&units)` answers Granted, NoUnit or Full. The key travels in
> `FabricToken`'s sequence (`tag:1 | generation:23 | index:24`), every
> bit checked; a caller no longer supplies it. A fabric waiter dropped
> before delivery leaves its holder Orphaned until its request
> completes. `KeyedGate<K, V, Cleanup>` and `IoGate` keep their caller's
> key, both limits and `Duplicate`. A keyed wait registered with
> `register_held()` gives its queue a `GateHold`: `waiting(&hold)`
> replaces `has_waiter(key)` in the cold-read note below, and the holder
> returns at `release(hold)`. The cold gate is built with `ColdReads`,
> not before the cell serves, until the cold-read host is built before
> serving (a deviation, expiry 2027-01-31). `WaitList` and
> `WatermarkGate` take one wait node per parked task from a per-cell
> pool; `WaitList`'s keys, FIFO, `wake_one`, `wake_all` and baton are
> unchanged, and no type joins the suspension primitives sketched below.
> No wire, durable or token layout changes. Built: D2's task classes,
> `reserve`'s four answers, `wake(TaskId)` and `park()`; D4's fabric gate,
> with its units, minted keys and orphaned holders, and the keyed gates'
> holds, `has_waiter` deleted; and D7's generation policies. A keyed
> gate's key is a `GateKey`, its exact `u64` word: `u64`,
> `CompletionToken` or the cold gate's `LogicalId`, a sealed set that no
> crate outside the runtime implements. D5 is built. A cell
> builds one wait-node pool before it serves: `WaitNodes::build` answers
> its `T` nodes, one for each task slot of its classes, on its census
> (row `wait-nodes`), with the seat of its one `WatermarkGate`, the gate's
> heap entries built in the pool's steps. Each of the cell's `WaitList`s
> takes the pool at its constructor, and `WatermarkGate::build(seat)`
> consumes the seat, which is move-only, so a pool has one gate. A
> list's wait takes its node at its first poll, not at
> `wait(key)`, so a key's FIFO is in first-poll order, and returns it at
> the poll that reads its wake or at its drop; dropped while queued, it
> unlinks in O(1). `WaitList::unit` keeps the unit key's one pair of ends
> in its own state, with no map and no refusal. `WaitList::keyed` holds
> every key it serves in a capped map filled at its build and admits none
> after: a refused map, or a cap short of its keys, answers `KeysRefused`
> before the cell serves. A list's keys are the unit key, `u8`, `u16`,
> `u32`, `u64` and `CellId` (ADR-0151 D1). A first poll that finds no
> free node, or no entry for its key, counts `wait_nodes_full` in
> `INFO tripwires`, wakes its task and is Ready at its next poll with no
> wake landed: `ListWait::starved()` says so, and a caller that counts
> on a wake waits again. The watermark gate is a minimum heap by LSN over
> the same pool: a wait at or below the watermark is Ready at its first
> poll with no node; above it, it takes a node and a heap entry at that
> poll and gives both back at the poll that reads its wake or at its
> drop, so no cancelled state exists (`interfaces-m2` section 2 holds
> its rows). The executor's and the gate module's lines below are as
> built.

> **Accepted 2026-11-20, built — ADR-0177 A2:**
> `WatermarkGate`'s wake is budgeted. `advance(lsn)` moves the watermark
> and wakes nothing; `wake_covered(budget)` wakes the queued waits at or
> below it in LSN order, at most `budget` a call, and answers how many;
> `owes()` says whether a covered wait may be left. The durable plane
> calls it at a sync's completion and at the head of each LOG step, at
> most `ACK_WAKES_PER_TURN` (1,024) between two LOG steps of a cell.

> **Accepted 2026-12-09, implementation open — ADR-0233:** ADR-0177 is superseded whole by
> ADR-0233, which restates its D1 to D8 with both amendments; the two ADR-0177 notes above
> read ADR-0233's decisions of the same numbers. ADR-0233 adds one task class, `idx-rebuild`:
> a cell's own index rebuild program, one slot a cell with one fabric gate unit, made by
> MAINTAIN under a permit and ending with its program. No line of the sketch below moves.

> **Accepted 2026-10-19, built — ADR-0003 A1:** a standard
> `Waker` is thread-safe. Its data names a `Sync` wake bridge whose only
> atomics are its foreign lane's; on its own cell's thread a waker
> operation runs no atomic read-modify-write. A wake from another thread
> is queued on the executor's remote stack and delivered at its next
> `run_ready`, and `has_ready` reports it; a parked loop reaches it within
> its park ceiling, at most 100 ms (`LoopConfig::park_default` is a
> `ParkCeiling`). A waker that outlives its executor keeps its own header
> only, freed at its last drop on any thread. A clone that would make
> one lane count more than 2⁶⁰ − 1 live wakers aborts the process, as
> `Rc`'s does at its bound. The sketch's "Rc wakers (no atomics)" reads
> "bridge wakers (no atomics on the owner lane)". No signature in this
> document changes.

> **Accepted 2026-09-22, built for D1–D3 — ADR-0154:** fixed timer ownership and
> bounded callback delivery: a typed `on_timer` notice from owners the
> host reserved, never a raw key. Fallible boot construction admits
> fixed TimerSet owner positions and an indexed minimum heap.
> Cancel/replace physically removes the prior entry; owner/arm identities
> are checked and do not wrap. Delivery keeps the position through
> synchronous callback consumption, with at most 64 callbacks per native
> turn and one successor after consumption. LoopCx exposes admitted
> owner/arm operations, not unbounded advance or allowance reset. The
> runtime retains the terminal receipt; a raw route key cannot authorize
> callback delivery to a replacement owner. A full set refuses before
> publication and never allocates or drops a wake; arming an owner during
> its delivery answers Busy; a stale owner, arm or receipt gets a typed
> stale result; and close wins over a successor. A deadline is normalized
> to no earlier than the next millisecond after the current turn, and
> clock-range exhaustion is a typed error before arming (ADR-0154 D1–D3).
> The sketch below is the built shape. The ten phases, one backend entry
> and existing gates remain unchanged. D4's cold-host role and A1's
> retirement role are not yet built.

> **Accepted 2026-09-22, implementation open — ADR-0147:** bounded accept
> admission and terminal parking replaces native multishot accept with
> bounded batches. It adds `IoOp::AcceptPark { listener: RawFd, token:
> CompletionToken }`, `CompletionResult::AcceptParked`, and the routing
> classes `TokenClass::RefusalSend` / `TokenClass::RefusalClose`; the
> token layout is unchanged. A stale generation never retargets a
> successor listener, and an exhausted generation retires its identity
> instead of wrapping. A native socket stays counted from delivery until a
> reserved connection slot, a fabric handoff or its terminal close takes
> it. Each listener has at most 16 one-shot accept attempts
> (`ACCEPT_ATTEMPTS_PER_LISTENER`) and each cell at most 64 native
> custodies (`NATIVE_ACCEPT_CUSTODIES_PER_CELL`): a cell parks at 48 and
> resumes only after `AcceptParked`, with at most 32 left. An accept error
> parks production too, and neither its retry timer nor an unrelated close
> clears an explicit park (ADR-0147 D1–D3). `AcceptParked` settles both
> original accept and cancellation completions, not just the cancel
> request. The sketch below is the implemented shape; these additions are
> not built.

> **Accepted 2026-10-19, implementation open — ADR-0179:** driver op
> admission. Each op the driver holds takes a slot of its class's slab,
> from admission to its last completion and, if it was cancelled, its
> cancellation's; the shares are derived at boot from the cell's capacity
> (connections, refused-socket custody, listeners) and the producers'
> constants. `push` still never fails: at the next entry an op of a full
> class completes `Error { errno: ENOBUFS, buf }` if it is a `RecvArm` or
> a `Send`, with its buffer and no syscall, and otherwise waits in push
> order for the first entry with room. A `RecvArm` on an armed descriptor
> issues nothing; a re-arm while its receive is being cancelled waits for
> both completions, and `Closed` follows the completions of every op the
> close cancelled and of their cancellations. The ring's completion queue
> is 1,024 entries; a completion past it waits in the kernel, in order, for
> the next entry.

> (edition-2024 keyword), the Pin-sound `PollImmediate` shape,
> `FabricGate<V>`, `submit_stats()`/`performance_tier`, fallible
> `run_iteration`, `CellPlane::on_timer`.
>
> **Extended at M2-S05 under the freeze discipline (ADR-0013):** `IoOp`
> gains `LogWrite`/`Fdatasync`, `CompletionResult` gains
> `LogWritten`/`Synced`, `TokenClass` gains `LogWrite = 5`/`Fsync = 6`.
> Layouts unchanged; the new surface is documented in `interfaces-m2.md`.
>
> **Extended at M4-S04 under the same discipline:** `IoOp` gains
> `TierRead { fd, offset, buf: StableBytesMut, token }` (positional
> cold-tier read; short reads resubmitted internally — the completion
> means the buffer is FULL), `CompletionResult` gains `TierRead`,
> `TokenClass` gains `TierRead = 10`, and `StableBytesMut` joins
> `StableBytes` as the writable stable-range handoff. Layouts unchanged.
>
> **Extended under the same discipline (ADR-0247, ADR-0242 D7, ADR-0255
> D7):** a tier file's three calls that block are driver operations.
> `IoOp` gains
> `TierOpen { dir: DirFd, name: StableName, mode: TierIoMode, token }` (a
> sealed file's open, for reading),
> `TierCreate { dir, name, mode, token }` (an exclusive create, opened to
> write and read) and `DirSync { fd: DirFd, token }` (a directory's full
> sync). `DirFd` is `inf-foundation`'s: no other operation takes it, and its
> number is read under a `driver:` allow alone.
> `CompletionResult` gains `TierOpened { fd }`, the end of an open and of a
> create alike: the token's class tells them apart, and the consumer ends
> the descriptor with one `Close`. A `DirSync` ends in `Synced`. A failure is
> `Error { errno }`, classified by its consumer. `TokenClass` gains seven
> routing-only classes: `TierOpen = 14`, `TierClose = 15`,
> `TierCreate = 16`, `DirSync = 17`, `ExtentWrite = 18` (an extent's
> `LogWrite`), `ExtentSync = 19` (its last write's linked barrier) and
> `ExtentClose = 20` (its `Close`). `TierCreate`, `DirSync` and the last three
> are the extents' alone: a
> `DirSync` of the log, a checkpoint, a root or a flush round carries its
> asker's class (`Fsync`, `ManifestSync`, `TierFlushSync`; ADR-0261 D1) and is
> charged in it. A token's slot is the extent's unit, 0 to 15, or for a
> `DirSync` the namespace's position on the cell, 0 to 63. In the device's
> budget `ExtentWrite`, `ExtentSync` and `DirSync` are `BlobWrite`'s: the bytes
> a write carries and one operation each, charged at the push and never put
> off; the other four are offered to no class (ADR-0261 D3). The plane routes
> a completion by one exhaustive match over the class in each result that more
> than one class ends in. Token layout unchanged. `StableName` joins `StableBytes` as the
> stable name of a file relative to its directory; `TierIoMode` lives in
> `inf-foundation`, and `inf-log` exports it still.
>
> | Rule | Where it holds |
> |---|---|
> | A create makes nothing durable: its bytes wait for a barrier on the descriptor, its name for a `DirSync` pushed after `TierOpened` was reaped | every backend |
> | An error of a create does not say that no name was left; whoever chose the name unlinks it | every backend |
> | After a failed `DirSync` no later one proves a name that was not durable then, whichever file it is | the kernel's rule, modelled by the simulated disk |
> | `Direct` is `O_DIRECT` or an error, never buffered in silence; that the mode is real is the consumer's check | io_uring; kqueue refuses `Direct` before any call |
> | The call runs off the loop's thread | io_uring and the simulated driver; on kqueue it runs on the thread, the development tier's deviation |
> | A `Close` reaches no operation of a file or of a directory, and `Closed` waits for none; the consumer closes after its last one on the descriptor ended | every backend |
>
> No shipped path pushes a `TierOpen` or a `TierCreate` yet. ADR-0179 D2's two class terms
> for a window's opens and closes come with that ADR's class slabs, which are
> not built.
>
> **Amended at M4.5-S34 under the same discipline (ADR-0086 D1):**
> `IoOp::LogWrite`'s `fsync_token: Option<CompletionToken>` became
> `barrier: WriteBarrier { None | WriteThrough | LinkedFsync { fsync_token } }`
> — one frame, one barrier; `WriteThrough` (`RWF_DSYNC` on `O_DIRECT`,
> the FUA class) makes `LogWritten` the frame's durability fact.
> `TokenClass` gains `ZeroFillWrite = 13` (routing-only). Layouts
> unchanged; the surface is documented in `interfaces-m2.md`.
> The first real consumer of the `IoGate` seam; the cold-read path
> freezes at M4 exit after S08 hardens it.
>
> **Amended 2026-09-30 (ADR-0167 D1/D2):**
> `IoOp::TierRead.offset` and `IoOp::LogWrite.offset` are
> `inf_foundation::FileOffset`, not `u64`: a position in
> `0..=FILE_OFFSET_BYTES_MAX` (`i64::MAX − u32::MAX`), so an op's span
> end is at most `i64::MAX` and never the kernel's `−1` current-position
> sentinel. It is built only by the range check `FileOffset::new`
> (refused as `FileOffsetRefused`, carrying the value) or the total
> `from_u32_bytes`; backends read `bytes_after` and `position_after`.
> Token layout unchanged.
>
> **Extended at M4-S08 under the same discipline:** `BackendDriver`
> gains `register_tier_pool(&mut self, pool: &mut AlignedPool)` (default
> no-op — readiness/sim backends serve `TierRead` positionally either
> way). On io_uring a call makes the aligned pool's buffers the ring's
> registered-buffer table, replacing the boot-time recv-pool
> registration (a capability probe with no consumer; io_uring has one
> table); in-range `TierRead` ops then take the fixed-buffer read opcode,
> and registration failure degrades `Capabilities::fixed_buffers` instead
> of failing boot. No shipped path calls it: the server builds its
> cold-read pool (`TierCell::create_ns`) unregistered, so every cold read
> is a plain positional `Read`; one test and two benches register. ADR-0153
> (below) replaces the method; until it is built, no cold read uses a
> fixed buffer. The custody
> vocabulary above it — `ColdReads` / `ColdDone` / `TierFileId` in
> `inf_runtime::cold` — is the cold-read-path freeze content
> (aligned-pool contract, `IoToken` usage, per-file pins, and the
> `inflight_total` concurrency-limit hook S10 consumes).
>
> **Reshaped at M4-S10 (pre-freeze — the cold-read path freezes at M4
> exit, ADR-0055):** `ColdReads::issue` (eager lease + op build) is
> replaced by `enqueue(fd, file, offset, len, ReadClass, now_us) →
> ColdWait` + `drain(push) → issued` — bounded per-class intent FIFOs,
> per-cell device-QD cap, 3:1 foreground:maintain deficit, and
> adjacent/overlapping same-file coalescing with shared-window `ColdDone`
> fan-out (last drop releases the lease). `on_completion` gained the
> injected `now_us` and returned the delivered-waiter count;
> `record_completion` and `deliver_ready` have replaced it (ADR-0181 R1,
> below). The driver contract is untouched: a merged read is one ordinary `TierRead` whose
> window fits one pool buffer (the `ReadFixed` upgrade applies only to a
> registered pool).
> `KeyedGate` gained `has_waiter` (drain-side stale-intent skip);
> `waiting(&GateHold)`, asked through the queued intent's hold, has
> replaced it (ADR-0177 D4, above). No
> `IoOp`/`CompletionResult`/`TokenClass` layout change.
>
> **Amended 2026-09-30 (ADR-0167 D3):** `enqueue`
> checks the position, then `len == 0`, then `len > buf_size` (on the
> `usize`), before the queue bound and before any state changes, and
> answers the first fault with the permanent
> `ColdRefused::Unrepresentable(OffsetAboveMax | EmptyWindow |
> WindowAboveMax)`, carrying the refused value where there is one, even
> when the class queue is full; it changes no depth, pin, token or
> counter. `ColdRefused` is exhaustive. `with_config` panics on a pool
> buffer above `DRIVER_OP_BYTES_MAX` (`u32::MAX`). A merged read's span
> end is `bytes_after(len)`, and a union stays within `buf_size`.
>
> **Accepted 2026-12-11, implementation open — ADR-0242:** `ColdReads` gains
> `take_unpinned() -> bool`, true once after a file's pin count reached zero;
> the plane reads it once a turn in MAINTAIN and in `before_park`. `enqueue`,
> `drain`, `record_completion`, `deliver_ready` and `inflight_on` are unchanged.

> **Accepted 2026-09-22, implementation open — ADR-0152:** bounded
> cold-read result delivery replaces the implemented full `on_completion
> -> delivered_count` fan-out above with `record_completion(token, result,
> now_us) -> ()`, `deliver_ready(&mut ColdDeliveryBudget, now_us) ->
> ColdDeliveryProgress` and `has_ready_delivery() -> bool`. One host-turn
> allowance covers at most 64 logical deliveries, including orphan
> cleanup. The cell's execute prelude specified by A1 below services it;
> pending delivery prevents parking. Device receipt returns QD, while
> file/buffer custody remains through final value drop. Routing and holder
> storage cover deferred delivery; latency includes that delay. A window
> goes Free → Issued (it owns the buffer, its member prefix and every file
> pin) → Ready at the device receipt → one member per budgeted step, and
> back to Free only when no unvisited member or delivered value remains; a
> cancelled member costs a step like an orphan. `cold_reads_inflight`
> keeps counting reads that await the device; pending-delivery members and
> windows and delivery work get their own counters; and `cold_read_p99_us`
> samples at logical delivery, with device-to-delivery delay observed
> apart (ADR-0152 D3, D4). The receipt, the budgeted delivery, the park
> veto and these counters are built, in the signature the ADR-0181 note
> below gives, and the `on_completion` fan-out is gone; the fixed waiter
> and window storage is not yet built.

> **Accepted 2026-09-22, built — ADR-0152 A1:** the optional
> early executor pass precedes `parse_execute`. The A1 correction adds a
> default-no-op `CellPlane::before_execute` hook after FABRIC-IN and
> before both scheduled executor passes, borrowing one native-turn cold
> budget from `LoopCx`.

> **Accepted 2026-09-22, implementation open — ADR-0152 A2:** bounded
> preparation adds a separate host-turn preparation budget to both cold
> drain calls and lends it through LoopCx. It forms complete bounded
> cohorts, keeps unexamined requests queued, reserves identity pairs at
> enqueue and adds typed progress/cancellation notification with one retry
> timer. Both `drain` and `drain_budgeted` receive `&mut
> ColdPreparationBudget` and return `ColdPreparationProgress`;
> `has_ready_preparation() -> bool` reads stored readiness. A turn spends
> at most `COLD_PREPARATION_WORK_PER_TURN` = 64 work units (a head
> inspection one, any other candidate two), so a cohort holds at most 31
> members. The drain reports `Idle`, `CpuPending`, `WaitDevice`,
> `WaitPool` or `WaitIoBudget`, and only `CpuPending` asks for another
> immediate turn. An exhausted identity pair is the permanent
> `ColdRefused::IdentityExhausted`, answered before any queue, gate or pin
> is published. A cancelled `ColdWait` notifies the cold owner after the
> gate restores custody (ADR-0152 A2).

> **Accepted 2026-10-19, implementation open — ADR-0181:** ADR-0181
> restates ADR-0152 with its A1 and A2 in one place (R1–R7) and is the
> cold-read delivery and preparation contract once accepted. Three
> changes: the two per-turn limits, `COLD_DELIVERIES_PER_TURN` and
> `COLD_PREPARATION_WORK_PER_TURN` (64 each), are `inf-runtime::limits`
> constants; `record_completion` takes the outcome as `Result<(), i32>`
> and returns `ColdReceipt`, not `()`; and `enqueue` takes the tiered
> lifetime its pin key names. The three notes above summarize it. Built:
> the two limits, `record_completion`'s signature, the `before_execute`
> delivery with its park veto, the stored readiness, the identity pairs
> with `ColdRefused::IdentityExhausted`, and the lifetime in the pin key:
> `enqueue` and `inflight_on` take a `PinKey`, made of a `LifetimeId` (the
> namespace's `NsId`) and a `TierFileId` by its one constructor, and
> `ColdDone::key` answers it where `ColdDone::file` answered the number.
> Not yet built: the preparation budget in `drain` and
> `drain_budgeted`, `ColdWait`'s cancellation notice, the retry timer and
> the fixed storage.

> **Accepted 2026-11-13, built — ADR-0181 A1:** the native cold turn is
> built at an iteration's first lend, never as the iteration begins. The
> loop keeps one private turn slot beside its groups and stamps it with
> the iteration count, which advances as each iteration begins and is
> always on; a lend whose slot another iteration built builds both
> budgets whole, and every later lend of the iteration shares what they
> left, at any step. The delivery lend is a call,
> `with_cold_delivery_budget(|budget| …)`, that charges the Foreground
> group the units its call spent as it returns; the preparation lend
> settles nothing. An iteration in which no step lends builds no turn and
> stores none, and the server's hook lends only when its host holds
> ready delivery.

> **Accepted 2026-09-22, implementation open — ADR-0153:** cold-pool
> construction and native registration establishes a fallible chunked pool
> and owned driver binding/release lifecycle. Registration remains on the
> issuer, with a ring-owned sparse table and bounded native
> batches/terminal tags. It replaces the borrowed register_tier_pool
> method with owned ColdPoolBind/ColdPoolClose operations and
> ColdPoolReady/ColdPoolReleased receipts. A binding reserves a
> non-wrapping pool identity and its native resource IDs before any
> effect, and an old, duplicate or foreign receipt never releases current
> backing. No cold read is admitted before the binding answers
> `ReadyFixed` or `ReadyPlain`, and a serving turn makes at most one
> registration call of at most 16 entries and 64 KiB. On failure or close
> the installed prefix is kept, reads and held values are joined, and the
> registrations are removed by the same bounded protocol (ADR-0153 D2–D4).

```rust
pub struct CompletionToken(u64);           // {class:8, slot:24, gen:32}
pub enum TokenClass { Accept, Recv, Send, Close, Wake }
impl CompletionToken {
    pub fn new(class: TokenClass, slot: u32, generation: u32) -> Self;  // slot < 2^24
    pub fn class(self) -> TokenClass;  pub fn slot(self) -> u32;
    pub fn generation(self) -> u32;    // `gen` is a reserved keyword (edition 2024)
    pub fn as_u64(self) -> u64;  pub fn from_u64(raw: u64) -> Option<Self>;
}

pub enum IoOp {
    /// Implemented accept: one arm yields Accepted until disarmed/error.
    /// Accepted ADR-0147's bounded batches and AcceptPark are not yet built.
    /// ADR-0118: an accept failure is classified by ONE table on
    /// every backend — `classify_accept_errno(errno) -> AcceptFailure::
    /// {Transient, Exhausted, Broken}`. Transient ⇒ nothing delivered, the arm
    /// stays up; Exhausted/Broken ⇒ one `Error` on the listener token and the
    /// arm is PARKED (never re-armed into the same failure). A parked arm
    /// resumes on a later `AcceptArm` (idempotent while armed) and, for
    /// Exhausted, on any `Closed` fd of the same driver. io_uring captures
    /// `RLIMIT_NOFILE` when the SQE is prepared: a raised limit lands at the
    /// next park/resume.
    AcceptArm { listener: RawFd, token: CompletionToken },
    /// Provided-buffer recv: the DRIVER leases recv buffers from the pool and
    /// delivers them in completions; the consumer must `release` each one.
    /// Multishot where the backend supports it; re-armed internally otherwise.
    RecvArm { fd: RawFd, token: CompletionToken },
    /// Backpressure seam (fabric credits exhausted → stop reading this conn).
    RecvDisarm { fd: RawFd },
    /// Completes only when all `len` bytes are written, or terminal error.
    /// Buffer was leased by the caller; ownership returns in the completion.
    Send { fd: RawFd, buf: BufferId, len: u32, token: CompletionToken },
    Close { fd: RawFd, token: CompletionToken },
}

pub struct Completion { pub token: CompletionToken, pub result: CompletionResult }
pub enum CompletionResult {
    Accepted { fd: RawFd },
    Recv { buf: BufferId, len: u32 },      // len == 0 ⇒ peer closed (EOF): the arm's last
                                            // completion; no Recv for the fd follows it until a
                                            // RecvArm (ADR-0196 A1.3)
    RecvDropped,                            // pool dry; recv paused, resumes itself
    Sent { buf: BufferId },
    Closed,
    Error { errno: i32, buf: Option<BufferId> }, // any held buffer ALWAYS returns
}

pub enum Wait { Poll, Park { timeout: Option<Duration> } }

pub struct Capabilities {                  // boot-logged feature probe
    pub backend: &'static str,
    pub multishot_accept: bool, pub multishot_recv: bool,
    pub provided_buffers: bool, pub fixed_buffers: bool,
    pub single_issuer: bool,    pub defer_taskrun: bool,
    /// kqueue dev tier is false — gate tooling rejects it mechanically.
    pub performance_tier: bool,
}
// `harvests`: of `syscalls`, the entries past the call's own made only to reap (ADR-0007 A1);
// kqueue and the simulator's driver answer 0.
pub struct SubmitStats { pub syscalls: u64, pub sqes: u64, pub cqes: u64, pub harvests: u64 }

pub trait BackendDriver {
    fn push(&mut self, op: IoOp);                       // queue; no syscall
    /// One backend entry for all queued submissions and their reap (L3); on io_uring further
    /// entries that only reap, within `HARVEST_COMPLETIONS_MAX` and `HARVEST_BYTES_MAX`.
    fn submit_and_reap(
        &mut self, pool: &mut BufferPool, wait: Wait, out: &mut Vec<Completion>,
    ) -> io::Result<usize>;
    fn register_pool(&mut self, pool: &mut BufferPool) -> io::Result<()>;
    fn capabilities(&self) -> Capabilities;
    fn submit_stats(&self) -> SubmitStats;              // feeds sqes_per_submit/cqes_per_reap
}
// impls: KqueueDriver (macOS dev tier) · UringDriver (linux + --features uring) · SimDriver (inf-sim)

// Executor (ADR-0003 A1, ADR-0177 D2): !Send futures, bridge wakers (no atomics on the owner
// lane), one fixed slab a task class, built before the cell serves. A permit's future is placed
// in its class's spare slot before its first poll, polled where it lies and dropped there: Ready
// at the first poll keeps no task, and a slot a waker still names is held Retired until that
// waker's last drop, then reclaimed by run_ready. A slot whose u64 generation is spent retires
// for good; a class with no slot left answers Exhausted, the cell's fail-stop (ADR-0177 D7).
pub struct ExecutorLayout;                  // a cell's classes, each slab on the cell's census
pub struct CellExecutor;
pub struct TaskClass;                       // erased and Copy; reserve checks its slab's instance
pub struct TaskId;                          // {class, slot, generation}; stale ids detectable
pub enum TaskAdmission<'a, F> { Granted(TaskPermit<'a, F>), Full, Exhausted, Foreign }
pub enum PollImmediate { Completed, Suspended(TaskId) }
pub enum Woken { Queued, AlreadyRunnable, Stale }
pub struct ExecutorProgress { pub tasks_polled: usize, pub slots_reclaimed: usize }
impl ExecutorLayout {
    pub fn new(census: &Rc<CapCensus>) -> ExecutorLayout;
    /// The factory is read for its future's type and never called.
    pub fn class<Args, Fac: TaskFactory<Args>>(&mut self, factory: &Fac, cap: Cap)
        -> Result<TaskClass, CapError>;
    pub fn build(self) -> Result<CellExecutor, ExecutorInitError>;
}
impl CellExecutor {
    pub fn reserve<F: Future<Output = ()> + 'static>(&mut self, class: TaskClass)
        -> TaskAdmission<'_, F>;
    pub fn wake(&mut self, id: TaskId) -> Woken;          // the owner's wake, by id
    pub fn run_ready(&mut self, budget: usize) -> ExecutorProgress;  // apart; sum ≤ budget
    pub fn has_ready(&self) -> bool;
    pub fn live_tasks(&self) -> usize;
    pub fn is_live(&self, id: TaskId) -> bool;
}
// A permit borrows its executor: used in the step that reserved it, never across an await.
impl<F: Future<Output = ()> + 'static> TaskPermit<'_, F> {
    /// Fast path: poll once in place; Completed ⇒ no task kept, the slot stays the spare.
    pub fn poll_immediate(self, make: impl FnOnce() -> F) -> PollImmediate;
    pub fn spawn_local(self, make: impl FnOnce() -> F) -> TaskId;   // polled by run_ready
}
pub fn park() -> Park;      // a leaf future: suspends once, stores no waker, woken by wake(id)
// Suspension primitives (typed, the only ways to suspend: the `gate` module and park() above):
// A gate's holders are fixed at its build; a value no waiter takes goes to its fixed Cleanup,
// and complete() answers Delivered or Orphan. One waiter a key; complete() may precede first poll.
pub struct KeyedGate<K: GateKey, V, C: Cleanup<V> = DropValue>;  // the caller's key (ADR-0177 D4)
    // K: u64, CompletionToken or LogicalId; GateKey is sealed (ADR-0151 D1)
    // build(cap, &census): routes and holders of cap; reserve(key) -> Granted(permit) | Duplicate
    // | Full; permit.register() -> wait, or register_held() -> (wait, GateHold); waiting(&hold);
    // release(hold); complete(key, value)
pub struct FabricGate<V, C: Cleanup<V> = DropValue>;  // mints its key; V = fabric reply payload
    // build(origin, units_max, holders, &census, &nodes); units(n) -> Option<GateUnits>;
    // reserve(&units) -> Granted(permit) | NoUnit | Full; permit.key() is the request's
    // FabricToken word; permit.register(&gate, sent) -> GateWait; complete(&gate, key, value,
    // now); wait.poll_unless(cx, stays) -> Poll<Result<V, S>>: a delivered value `stays` gives a
    // reason for is left where it is, its unit with it, for a later poll;
    // a wait dropped before its value leaves its holder Orphaned until the reply
    // (inf-fabric is ABOVE this crate in the DAG)
pub type IoGate = KeyedGate<CompletionToken, CompletionResult>;  // M7 seam, exists at M0
pub struct WaitList<K: ListKey>;   // key-keyed FIFO; wake_one/wake_all; baton-pass on drop;
                                   // unit(&nodes) or keyed(&nodes, cap, &census, keys)
                                   // -> Result<_, KeysRefused>; a ListWait reads starved()
pub struct WatermarkGate;          // LSN-keyed min-heap over the pool: build(seat); wait_for(lsn);
                                   // advance(to) wakes none; wake_covered(budget) -> woken, in
                                   // LSN order; owes() -> bool (ADR-0177 D5, A2)
// Not a suspension primitive: the cell's wait-node pool, taken by every WaitList (ADR-0177 D5).
pub struct WaitNodes;              // build(cap, &census) -> Result<WaitPool, CapError>; T nodes
pub struct WaitPool { pub nodes: WaitNodes, pub seat: WatermarkSeat }  // seat: move-only, one gate

// Reactor loop skeleton: the 10 steps with budgets + always-on iteration histogram.
pub trait CellPlane {
    fn on_completion(&mut self, cx: &mut LoopCx<'_>, c: Completion);   // 1 REAP dispatch
    fn on_timer<'n>(&mut self, cx: &mut LoopCx<'_>, notice: &'n TimerNotice) -> TimerOutcome<'n> { TimerOutcome::Complete } // one due arm
    fn fabric_in(&mut self, cx: &mut LoopCx<'_>) {}                    // 2
    fn before_execute(&mut self, cx: &mut LoopCx<'_>) {}               // execute prelude, ADR-0152 A1
    fn parse_execute(&mut self, cx: &mut LoopCx<'_>);                  // 3+4
    fn maintain(&mut self, cx: &mut LoopCx<'_>) {}                     // 5 (stats flush at M0)
    fn seal_log(&mut self, cx: &mut LoopCx<'_>) {}                     // 6 (no-op at M0)
    fn respond(&mut self, cx: &mut LoopCx<'_>);                        // 7
    fn fabric_out(&mut self, cx: &mut LoopCx<'_>) -> bool { false }    // 8; true = work pending
}
pub struct LoopCx<'a> {            // ops pushed here ride the NEXT single submit (L3)
    pub now: Nanos,
    pub pool: &'a mut BufferPool, pub executor: &'a mut CellExecutor,
    // timers(&mut self) -> Timers<'_>: arm, cancel, close, phase, successor, armed_max
    // push(IoOp): a Send's buffer goes InFlight (submit_send) until its
    //   completion, which the reactor answers with complete_send
    // budget(GroupClass) · charge(GroupClass, units) · note_fabric(msgs)
    // A private cold turn, both budgets, built at an iteration's first lend.
}
pub struct ColdDeliveryBudget { remaining: u32, spent: u32 } // private, non-Copy; no public reset/constructor
pub struct ColdPreparationBudget { remaining: u32, spent: u32 } // same restrictions, separate allowance
impl LoopCx<'_> {
    pub fn with_cold_delivery_budget<R>(&mut self, serve: impl FnOnce(&mut ColdDeliveryBudget) -> R) -> R;
    pub fn cold_preparation_budget(&mut self) -> &mut ColdPreparationBudget;
}
pub struct CellLoop<D: BackendDriver, C: Clock>;
impl CellLoop {
    /// Backend-fatal errors propagate; per-op failures are completions.
    pub fn run_iteration(&mut self, plane: &mut impl CellPlane) -> io::Result<IterStats>;
    pub fn iteration_histogram(&self) -> &LogHistogram;    // cumulative loop buckets
    pub fn tripwires(&self) -> [(&'static str, u64); 5];   // frozen names, M0-S19 scrape
}

// Timer set (ADR-0154) + scheduler groups v0 (E2 scope):
pub struct TimerSet;       // build(Cap, &census) -> Result<_, CapError>; reserve(route) -> Reserved
pub struct TimerOwner;     // a reserved position: slot, generation, the set's identity; not Clone
pub struct TimerArm;       // an owner and its arm sequence (Copy): cancel acts on this arm only
pub struct TimerNotice;    // the delivered arm and its route; only TimerSet::begin makes one
pub struct Successor<'n>;  // the notice's next deadline, checked when made; borrows it, not Clone
pub enum TimerOutcome<'n> { Complete, Successor(Successor<'n>) }
pub enum GroupClass { Foreground, Maintenance }
pub struct GroupScheduler;  // deficit-weighted, burst-capped; refill/budget/charge
```

## 4. `inf-fabric` — ring, mesh, credits, codec v0

> **Accepted 2026-09-22, implementation open — ADR-0150:** bounded,
> resumable reply emission adds `Outcome::StreamReady`, `Op::StreamStep`
> and `Op::StreamResult`. Separate progress credits carry chunk pulls and
> terminal cancellation; returning the opening request's data credit does
> not release its stream resources. `StreamReady` is outcome tag 6
> carrying the stream's request token and owner generation; `StreamStep`
> (opcode 8) and `StreamResult` (opcode 9) carry a progress token, the
> stream, a sequence and an action or result, little-endian; generation
> zero, an unknown tag or an oversized chunk is a decode error. Owner
> generations and sequences never wrap: exhaustion refuses before any
> effect. A chunk is at most `REPLY_CHUNK_BYTES_MAX` = 65,536 encoded
> bytes and fits one frame, and a ring needs `capacity >= 2 ×
> (data_credits + progress_credits)`, one progress credit per ring
> (ADR-0150 D3, D4, A1). The codec and data-credit sketch below are the
> implemented shape: these additions are not built, and they bound no
> retained reply's bytes.

> **ADR-0249 (2026-12-23) supersedes ADR-0229 whole; implementation open:** ADR-0229 supersedes
> ADR-0212 whole, and that ADR-0150; ADR-0249 restates the note above, with these additions.
> `StreamReady` also carries `measured:u8` and `length:u64`: the stream's
> whole encoded length, when its producer measured it before the first
> byte. `StreamResult` gains result `3`, `Released`: the producer's own
> end of a read stream. A progress token comes from one `u64` counter a
> directed pair and is never reused. `MeshConfig` gains
> `progress_credits`, at least 1, and a ring needs `ring_capacity ≥ 2 ×
> (data_credits + progress_credits)`: 16 in the shipped mesh, 1 at the
> default. A reply of at most one chunk travels inline and a larger one
> streams (ADR-0249 D3, D4). Built: the three payloads in the codec, with
> `Released`'s cause byte (`0` Capacity, `1` Changed); `MeshConfig`'s
> progress term; the mesh's progress lane (`stream_step` spends a progress
> credit, `stream_result` rides the reserved headroom, a drained
> `StreamResult` returns its credit); the producers and consumers of a
> remote `JSON.GET` and of an `INF.QL` page's document; the Keep, action
> `2` of a `StreamStep`, which asks for no bytes and names the next
> sequence of a stream that waits while its client is live, and result
> `4`, `Kept`, its answer, which advances nothing (ADR-0249 D4, D9). Not
> built: every other streamed reply.

> **ADR-0190 (2026-10-29):** `Outcome` has
> `ErrorReply(&'a [u8])`, outcome tag 7, encoded as `Bytes` is: a leg's
> reply whose outcome is `Error`. `Bytes` keeps tag 1 and carries only a
> reply whose outcome is `Success`. The tag is set from the reply's
> outcome where the owner sends and read back into it where the origin
> decodes, never from the bytes. `ErrCode` has `EmptyReply`, wire value
> 5: the origin's refusal of a zero-byte `Bytes` or `ErrorReply`, made
> where the owned reply is built, never in the codec, which stays total
> and decodes a zero-length reply. An unknown tag is still a decode error.
> Tag 6 is `StreamReady` (ADR-0150, above). The sketch below is the
> shape (ADR-0190 D3).

> **Accepted 2026-12-11, implementation open — ADR-0237:** ADR-0237
> restates ADR-0024 whole in its place. `QueryOp` is opcode 11 at codec
> v0: a data op of one credit, never in a `Batch`, no flags. Its payload
> is the token, then a leg: a tag byte and its fields. Tag 1, `Range
> { program, resume, items, limit }`, pages an index range; tag 2, `Count
> { program, resume, bound }`, counts a range or a point; tag 3, `Fetch
> { program, at }`, reads one record at its owner, a `$key` point or a
> stub's document. An unknown tag is a decode error. A leg is answered by
> one `Reply`, read by the leg sent: a `PageReply` for `Range` and
> `Fetch`, a `CountReply` for `Count`, and for a `Fetch` past one leg's
> bytes `StreamReady`, a read hold on that version. A leg the sketch
> below does not name is not built.

> **Accepted 2026-12-11, implementation open — ADR-0237 A2:** opcode 11
> gains tag 4, `Scan { program, at, work, items }`: one walk of a cell's
> record table for a `.SCAN` statement, from `at` (none: the table's
> start; or a boundary or in-group position, the cursor's scan fields),
> under `work` (groups loaded and occupied slots examined, 17 to 2,048, the
> peer's; 0 a decode error) and
> `items` (0: a `COUNT(*)` leg). It is answered by one `Reply` whose bytes
> are a `ScanReply`: an end (`Exhausted`, `Budget`, `Restart`, `Busy`),
> where the walk stopped on `Budget`, then the items or the two counts.
> A scan page's stub is a `Fetch` at `("", pk)` on its pk's cell. Codec
> version 0 does not move.

```rust
pub struct FabricToken(pub u64);           // {origin_cell:16, seq:48}; reply-routing key

// Codec v0 — frame header {version:u8, op:u8, flags:u16, len:u32}; payloads
// byte-exact round-trip (property-tested). Vocabulary:
pub enum Op<'a> {
    Read  { token: FabricToken, slot: KeySlot, key: &'a [u8] },
    Write { token: FabricToken, slot: KeySlot, key: &'a [u8], value: &'a [u8],
            expire_at: Option<Nanos>, flags: WriteFlags },
    /// Generic remote command execution, M0-experimental (M4 reshapes into Exec).
    /// args: ≤ MAX_APPLY_ARGS = 1024 slices — the client parser's argv bound
    /// (ADR-0120 D1), borrowed from the sender's slices or from the checked
    /// frame, never copied into the op (A1). A handler lays up to
    /// MAX_INLINE_APPLY_ARGS = 16 side by side on its stack, a wider argv in
    /// one exact-sized table (A1.1). Wire layout unchanged (D3).
    Apply { token: FabricToken, slot: KeySlot, cmd: u8,
            args: ApplyArgs<'a> /* a view of ≤ MAX_APPLY_ARGS slices */, program: bool },
    /// Named namespace; defaults 0..16 use Apply (ADR-0015 D1). Same bound.
    /// `lane` (ADR-0255 D3): the connection's slot mod 2^15, in the header's
    /// flag bits 1..=15, which every other opcode keeps reserved and zero.
    ApplyNs { token: FabricToken, slot: KeySlot, cmd: u8, ns: u32,
              args: ApplyArgs<'a> /* a view of ≤ MAX_APPLY_ARGS slices */, program: bool,
              lane: LaneNumber },
    Batch { ops: /* nested Read/Write/Apply, one destination */ },
    Reply { token: FabricToken, outcome: Outcome<'a> },
    /// ADR-0128 (additive opcode 7): an accepted socket handed to
    /// another cell of the process; the adopter answers Reply { Ok }. Never
    /// inside a Batch, no program mark. Accepted ADR-0147 changes that reply's
    /// publication point to connection admission or terminal refusal close;
    /// incoming credit backs custody until then. This lifetime is unbuilt.
    AdoptConn { token: FabricToken, fd: u32 },
    /// ADR-0249 D4 (opcodes 8, 9): the progress lane, never in a Batch, no flags.
    StreamStep { progress: ProgressToken, stream: StreamId, sequence: u64,
                 action: StreamAction },            // 0 Next | 1 Cancel | 2 Keep
    StreamResult { progress: ProgressToken, stream: StreamId, sequence: u64,
                   result: StreamResult<'a> },      // 0 Chunk | 1 Cancelled | 2 Stale | 3 Released(cause) | 4 Kept
    /// ADR-0216 D3 (opcode 10): a leg of an index DDL program to one peer,
    /// answered by Reply; a data op (one data credit), never in a Batch, no flags.
    IdxLeg { token: FabricToken, leg: IdxLeg<'a> },
    /// ADR-0141 D3, D4 (opcode 11): an INF.QL page's leg, never in a Batch,
    /// no flags; answered by Reply, read by the leg sent: a PageReply for
    /// Range and Fetch, a CountReply for Count, a ScanReply for Scan
    /// (ADR-0237 D6 to D8, A2); a Fetch past one leg's bytes by StreamReady,
    /// a read hold on that version.
    QueryOp { token: FabricToken, leg: QueryLeg<'a> },
    // QueryLeg: Range { program, resume, items, limit }   // tag 1
    //           Count { program, resume: Option<LegPosition>, bound: NonZeroU32 } // tag 2,
    //           its resume sought After its entry; a bound of 0 is a decode error
    //           Fetch { program, at: Option<LegPosition> }  // tag 3: one record, a $key
    //           point (no at) or a stub's (key, pk); read by decode_fetch_reply(bytes, at)
    //           Scan { program, at: Option<ScanPosition>, work: NonZeroU32,
    //           items: Option<NonZeroU32> }  // tag 4: a cell's record table walked
    //           from at; read by decode_scan_reply(bytes, work, items), or for a
    //           count leg decode_scan_count_reply(bytes, work) (ADR-0237 A2.3's two doors)
}
pub enum IdxLeg<'a> {   // leg tag byte; an unknown tag is a decode error
    ValidateCreate { id: u32, generation: u64, ns: u32, key_type: u8,
                     name: &'a [u8], program: &'a [u8] },          // 1
    Apply { id: u32, generation: u64, epoch: u64 },                 // 2
    Release, List,                                                  // 3, 4
    ValidateDrop { id: u32, generation: u64 },                      // 5
    ValidateRebuild { id: u32, old: u64, new: u64 },                // 6
}
// A query leg's answer: why it ended (Exhausted | Limit | Budget |
// Refused(Unbound | CapacityBusy | LimitReached)), its frontier (key, pk) and its
// items (key, pk, stored bytes or a stub's stored length); a refused leg carries
// no position. decode_page_reply is total. PageReplyWriter is its one writer, in
// steps: a gap for the head, each item as the leg consumes it (its stored bytes
// appended by their owner into the frame), then the head right-aligned in the gap;
// encode_page_reply is its whole-reply form.
pub struct PageReply<'a> { pub end: LegEnd, pub frontier: Option<LegPosition<'a>>,
                           pub items: Vec<PageItem<'a>> }
pub struct PageReplyWriter<'b> { /* begin(out, head_bytes_max), inline_item, stub_item,
                                    finish(end, frontier) -> Result<start, HeadOverGap> */ }
// A count leg's answer: its end (Exhausted | Budget | Refused(..), no Limit; end bytes
// 8 to 12, so either body read by the other's reader is InvalidTag), the last record
// it consumed, then matched and examined, each a u32. encode_count_reply is its one
// writer, decode_count_reply(bytes, bound) its one reader: a refused leg carries
// nothing, examined is at most the bound and all of it at Budget, and a leg that
// matched or examined names its position.
pub struct CountReply<'a> { pub end: CountEnd, pub position: Option<LegPosition<'a>>,
                            pub matched: u32, pub examined: u32 }
pub enum Outcome<'a> { Ok, Bytes(&'a [u8]), ErrorReply(&'a [u8]), Int(i64), Nil, Bool(bool),
                       Err(ErrCode), StreamReady { stream: StreamId, length: StreamLength } }
    // ErrorReply: tag 7; ErrCode::EmptyReply: 5; StreamReady: tag 6
pub struct StreamId { pub request_token: FabricToken, pub owner_generation: NonZeroU64 }
pub struct Chunk<'a>;   // Chunk::new(last, bytes): ≤ REPLY_CHUNK_BYTES_MAX, nonempty unless last
pub fn encode(op: &Op<'_>, out: &mut Vec<u8>);
pub fn decode(frame: &[u8]) -> Result<Op<'_>, CodecError>;

// SPSC ring: fixed power-of-two capacity, cache-padded indices,
// acquire/release only, batch publish/consume. Loom-modeled.
// Accepted ADR-0157 adds an owned-backing variant beside these types: a
// retained backing owner and two non-cloneable endpoints, fallible
// construction, eight slots for ADR-0156's cleanup jobs, capacity-first
// reservation and explicit budgeted retirement. Existing ring/mesh
// signatures are unchanged. Built: both variants run one algorithm.
pub struct Producer<T>; pub struct Consumer<T>;
pub fn ring<T>(capacity: usize) -> (Producer<T>, Consumer<T>);
impl Producer<T> { pub fn try_push(&mut self, v: T) -> Result<(), T>;
                   pub fn publish_batch(&mut self, it: impl Iterator<Item=T>) -> usize; }
impl Consumer<T> { pub fn consume_batch(&mut self, max: usize, f: impl FnMut(T)) -> usize; }
// The retained variant (RETAINED_RING_SLOTS = 8; each block ≤ 65,536 B):
impl RetainedRing<T> { pub fn admit() -> Result<Self, RingLayoutRefused>;
    pub fn build_step(&mut self, steps: &mut RingSteps) -> RingPhase;
    pub fn split(&mut self) -> Option<(RetainedProducer<T>, RetainedConsumer<T>)>;
    pub fn cancel(&mut self) -> RingPhase; pub fn join(&mut self) -> RingPhase;
    pub fn retire_step(&mut self, steps: &mut RingSteps, sink: impl FnOnce(T)) -> RingPhase; }
   // a drop before RingPhase::Terminal fails stop and frees nothing
impl RetainedProducer<T> { pub fn reserve(&mut self, want: usize) -> Reservation<'_, T>; }
impl Reservation<'_, T> { pub fn permit(&mut self) -> Option<Permit<'_, '_, T>>;
                          pub fn publish(self) -> usize; }   // its drop publishes too
impl Permit<'_, '_, T> { pub fn write(self, v: T); }
impl RetainedConsumer<T> { pub fn consume_batch(&mut self, max: usize, f: impl FnMut(T)) -> usize; }
   // each endpoint's drop is its one Release decrement; the join is an Acquire zero

// Mesh: N×(N−1) ring pairs + single-writer doorbells + credit flow control.
// (implemented — the code is the spec)
pub struct MeshConfig { pub ring_capacity: usize, pub data_credits: u32, pub progress_credits: u32 }
impl MeshConfig { pub const fn has_reply_headroom(self) -> bool; }
   // has_reply_headroom: progress_credits ≥ PROGRESS_CREDITS_PER_RING and
   // ring_capacity ≥ 2 × (data_credits + progress_credits), the relation's
   // one statement, which construction asserts: the reserved reply and
   // progress headroom that makes `reply` infallible (deadlock freedom).
   // The default's data credits are DEFAULT_RING_CAPACITY / 2 −
   // PROGRESS_CREDITS_PER_RING (ADR-0212 D3).
pub enum SendError { NoCredit { needed: u32, available: u32 } }
pub struct Mesh;
pub struct CellFabric;                      // one per cell; moved to its thread
impl Mesh { pub fn new(cells: u16, cfg: MeshConfig) -> Vec<CellFabric>; }
impl CellFabric {
    pub fn cell(&self) -> CellId;
    pub fn next_token(&mut self) -> FabricToken;
    /// Stages toward `to`, consuming credits PER OP (Batch of k costs k).
    /// Err(NoCredit) ⇒ caller must backpressure (RecvDisarm the originating
    /// connection), never queue unbounded.
    pub fn send(&mut self, to: CellId, op: &Op<'_>) -> Result<(), SendError>;
    /// Credit-free (reserved headroom) — always sendable (deadlock freedom).
    pub fn reply(&mut self, to: CellId, token: FabricToken, outcome: &Outcome<'_>);
    pub fn flush(&mut self) -> usize;       // FABRIC-OUT: publish batches + doorbells
    /// FABRIC-IN. Reply frames return their credit BEFORE `f` sees them.
    pub fn drain(&mut self, max: usize, f: impl FnMut(CellId, Op<'_>)) -> usize;
    pub fn doorbell_pending(&self) -> bool;
    pub fn credits(&self, to: CellId) -> u32;       // backpressure probe (E5)
    // ops in flight to `to`: a count of frames; their bytes are not bounded
    pub fn outstanding(&self, to: CellId) -> u32;
    // always-on counters; outside inf-fabric only drain_skip_streak_max is read
    pub fn stats(&self) -> FabricStats;
}
```

> **ADR-0192 (2026-10-29), built:** deadlock freedom holds
> under a condition on the server. A reply sent in the drain pass that read
> its op cannot wait: `reply` is credit-free and the drain never blocks or
> sends. A reply a cell defers past that drain may wait only on (a) its own
> cell's loop — staging space, the durable watermark, a cold read, an extent
> turn, a tail stall, an earlier op in the namespace queue — or on (b) data
> ops sent from credits no deferrable op can hold, each answered in the
> drain pass that reads it, and the earlier ops in the publish queue, whose
> consumer waits only on such ops. No task holds a resource of (a) while it
> waits on a general credit or on the reply to a general op. A reply to a
> (b) op is sent in a drain, so holding a queue across it closes no cycle.
> The server spends a cell's credits toward a peer through two paths only.
> A general send stages only if at least one credit toward the peer stays
> free after it; its op is a point op, never a `Batch`, so it costs one.
> The owner's publish fan may take that last one, with at most one fan leg
> in flight toward each peer (a fan settles before the next opens), so a
> fan leg never waits. A cross-cell transaction's credits reserved at
> admission come from the general window. `MeshConfig` gains
> `has_reply_headroom`, the one statement of the ring relation above,
> which construction asserts. The shipped binary and the simulator build
> every mesh through one checked constructor, which refuses
> `data_credits ≤ 1`, a ring that is not a power of two and a mesh
> `has_reply_headroom` refuses; test meshes keep a debug assertion. `send`,
> `reply`, `drain`, `SendError` and the relation's value are unchanged. The
> block above is the built shape (ADR-0192 D1, D2, D5).

**Execution origin (ADR-0115 D2–D5).** `Apply` and `ApplyNs` carry
`program: bool`: `false` for forwarded client argv, `true` for legs composed
by a plane program. Codec v0 header bit 0 is `FLAG_PROGRAM = 1`, set iff
`program`; bits 1–15 remain reserved (`CodecError::ReservedFlags`). Bit 0
on any other opcode is `CodecError::FlagNotApplicable`; a Batch's children
carry their own origin. Namespace encoding and argument bounds are unchanged.

The send funnels require `ApplyOrigin::{Client, Program}`. Receivers
propagate the mark into `ConnCx::program`, including staged and
namespace-parked execution; local composed legs set the same context field.
Ordinary connections start with `program = false`. `CmdFlags::INTERNAL`
commands are refused as unknown before arity checks on client execution,
and hidden by client `COMMAND` introspection. Pre-registry program verbs
are intercepted only for marked execution. This is an execution class
between cells in one process, not authentication or an ACL capability
(ADR-0115).

## 5. `inf-wire` — RESP port + command metadata (implemented — the code is the spec)

> Deviation from the original sketch: `FrameIter` is a **lending**
> iterator — `next(&mut self) -> Option<Parsed<'_>>`, items borrow the
> iterator. The sketched plain `Iterator` was unsound: accumulator-backed
> frames could outlive accumulator maintenance. The lending shape also
> compiler-enforces the "frames never outlive EXECUTE unless copied"
> retention rule.

> **ADR-0190 (2026-10-29):** a reply carries its
> outcome beside its bytes. `ReplyOutcome::{Success, Error}` is one byte
> the writer sets. A `ReplyBuf` holds a reply's bytes with where the reply
> began and its outcome (the ADR-0190 A1 note below): a `ReplyStream`
> opens one at its buffer's end, `OpenReply::new` clears its buffer and
> opens one at 0. `OwnedReply` is the closed form, built only by
> `OpenReply::finish`, by `ReplyBuf::detach` (a copy of the reply's
> bytes with its outcome, the buffer left at the reply's start) or by
> `OwnedReply::received(bytes, outcome) -> Result<OwnedReply, ZeroByteReply>`,
> which refuses zero bytes and returns them; `OwnedReply::reopen` is the
> inverse of `finish`, bytes and outcome kept. A reply is read through
> `outcome()`, `is_error()`, `bytes()` and `into_bytes()`; an open
> reply's bytes are its buffer's from its start, read through its
> `bytes()`. `RespWriter::new` takes `&mut ReplyBuf`, not `&mut Vec<u8>`;
> its frame methods are as before, and it has `encoded(bytes)`, the one entry for bytes another writer
> encoded (a nested element, a frame after the first), which leaves the
> outcome alone — a whole reply is moved, never pasted. `error` and
> `error_bytes` set `Error` only when they write the reply's first frame;
> a nested error element leaves the outcome; `rollback` to the reply's
> start, and `clear`, reset it to `Success` and leave every byte before
> the reply's start. The outcome is `Error` iff
> the reply's top-level frame is an error line, and no reader of a reply
> decides from its bytes. The sketch below is the shape (ADR-0190 D1).

> **ADR-0190 A1 (2026-10-30):** the open reply
> lives beside its buffer. `ReplyBuf` owns its bytes with the reply's
> start and outcome and has no public constructor: it is reached as
> `&mut ReplyBuf` from a `ReplyStream` (a buffer of successive replies,
> a connection's output or an owner's reply scratch), whose `open()`
> starts the next reply at the buffer's end with outcome `Success`, or
> from an `OpenReply` (one owned reply over a pool buffer, opened at 0),
> whose `reply()` lends it. `Reply<B>`, `ReplyBuf::over` and
> `OpenReply::lend` go. `RespWriter::new` takes `&mut ReplyBuf`; the
> writer holds the reply and the protocol, and its frame methods are as
> before. A stream's buffer is read, sent, appended to and emptied only
> between replies (`as_bytes`, `consume`, `emit`, `discard`).
> `OwnedReply::success()` answers a `SuccessView` of a
> `Success` reply's bytes, or `ErrorPassthrough` for an `Error` reply;
> a value decoder of a leg's bytes takes only a `SuccessView`, so no
> decoder reads a reply whose outcome was not read.

```rust
// Parser: per-connection state over borrowed input; a frame that spans feeds
// accumulates (bounded: hard cap → typed error, the Vortex lesson), and each
// feed parses the accumulated bytes again from their start. Multibulk frames
// parse with ZERO scanning (length-directed); payload bytes are copied into
// the accumulator when a frame spans feeds, and are never inspected.
pub struct ConnParser;                      // one per connection
pub enum Parsed<'a> { Command(ArgvRef<'a>), Inline(ArgvRef<'a>), Incomplete, ProtocolError(WireError) }
pub struct ParserLimits { pub max_bulk_bytes: usize, pub max_frame_bytes: usize, pub max_args: usize }
//  ADR-0122: `max_bulk_bytes` = `proto-max-bulk-len` (16 MiB default), checked from the
//  length line; `max_frame_bytes` = the whole frame (bulk cap + 64 KiB headroom),
//  checked from the declared layout — the accumulator bound is per frame, not per bulk.
impl ConnParser {
    pub fn new(limits: ParserLimits) -> Self;
    pub fn feed<'p>(&'p mut self, input: &'p [u8]) -> FrameIter<'p>;
    pub fn buffered(&self) -> usize;        // accumulator occupancy (bound asserts)
    pub fn is_poisoned(&self) -> bool;      // protocol error ⇒ close the connection
    pub fn limits(&self) -> ParserLimits;
    pub fn set_limits(&mut self, limits: ParserLimits); // CONFIG SET proto-max-bulk-len (ADR-0122)
}
impl FrameIter<'_> {
    /// Lending: `while let Some(p) = iter.next()`. Drive to None (or drop —
    /// unconsumed bytes carry to the next feed either way).
    pub fn next(&mut self) -> Option<Parsed<'_>>;
}
pub struct ArgvRef<'a>;   // argv[i] -> &'a [u8]; offset-based over the frame;
                          // no alloc ≤ 16 args (INLINE_ARGS), heap spill beyond

// Serializer: RESP2/RESP3 selected per connection (HELLO).
pub enum Protocol { Resp2, Resp3 }
pub enum ReplyOutcome { Success, Error }    // ADR-0190 D1: set by the writer
pub struct ReplyBuf;                        // one open reply: bytes, its start, its outcome
pub struct ReplyStream;                     // successive replies: open / emit / consume
pub struct OpenReply;                       // one reply over a pool buffer: reply / finish
pub struct OwnedReply;                      // finish / detach / received(bytes, outcome)
pub struct RespWriter<'b>;                  // over &mut ReplyBuf (one reply)
  // simple / error / error_bytes / int / bulk / null / null_array /
  // array_header / map_header / bool / double / verbatim / big_number —
  // RESP2/3 variants selected by `Protocol`; stack-buffer itoa, no allocation.
  // Line-framed replies (`simple`, `error`, `error_bytes`) SANITIZE their
  // text: a leading/trailing CR/LF run is trimmed and any remaining CR/LF
  // becomes a space, byte-for-byte as redis-server 8.0.5 does
  // (`sdstrim` + `sdsmapchars`). Amended 2026-09-01 by ADR-0097 — the
  // former contract ("text must not contain CR/LF; debug-asserted") was a
  // caller precondition that twelve live call sites violated with client
  // bytes, which let a client open a second RESP frame inside its own reply.
  // `error_bytes` takes raw argv bytes, which need not be UTF-8.
  // Length-prefixed replies are never sanitized.
  // `bulk_patched` (the M3 build-in-place bulk, ADR-0041 D10) has a TOTAL
  // header patch since 2026-09-01 (ADR-0099): the 8-digit
  // reserve is a fast path, not a bound — a payload needing more digits
  // takes a cold in-place widening. `try_bulk_patched` is the fallible
  // variant: a failing builder rolls the buffer back to the frame start
  // (no partial frame can escape), for reply-byte budgets that refuse
  // mid-serialization (`inf-doc`'s `serialize_*_bounded`,
  // `doc-max-reply-bytes`).
  // `mark` / `rollback` / `buffered_bytes` (ADR-0099 A1): `mark()` returns
  // a `ReplyMark` (not `Copy`) where one command's reply starts;
  // `rollback(&mark)` truncates everything written since and keeps earlier
  // pipelined replies; `buffered_bytes()` is the whole buffer's length. A
  // whole-reply byte account charges against the mark and rolls back to it
  // on refusal. `inf_wire::limits` owns the two frame bounds such an
  // account needs: `PATCHED_HEADER_SLACK_BYTES` (7, how far a patched
  // bulk's reserved header can shrink) and `DOUBLE_REPLY_BYTES_MAX` (344,
  // the widest `double` frame).

// Command metadata (frozen schema): name, arity, flags, key spec.
// EXPIREAT is not in the M0 surface (matches the S15 list); registry is the
// single growth point — the perfect-hash table is derived at compile time
// and the build FAILS on bucket collision.
pub enum CommandId { Ping, Echo, Hello, Get, Set, Setnx, Setex, Psetex, Getset, Getdel,
    Del, Exists, Type, Incr, Decr, IncrBy, DecrBy, Append, Strlen,
    Expire, Pexpire, Ttl, Pttl, Persist, Info, Command }
pub struct CommandMeta {
    pub id: CommandId, pub name: &'static str,
    pub arity: i8,                          // Redis convention: negative = at-least
    pub flags: CmdFlags,                    // READONLY | WRITE | ADMIN | FAST
    pub keys: KeySpec,                      // { first: u8, last: i8, step: u8 }; 0 = no keys
    pub value: ValueSpec,                   // what a write stores, by argument (ADR-0255 D2)
    pub reads: ReadSpec,                    // whether it needs its key's value (ADR-0255 D3)
    pub reply: ReplyClass,                  // what it answers (ADR-0143 A1.2)
}
// None: the command grows no key. Computed: what it stores is no argument's bytes (a
// number, a copy, a document). Whole(n), EachPair: the arguments size what is stored.
// Suffix(n) (APPEND), Patch(n) (SETRANGE): the old value does too, which only the key's
// owner has.
pub enum ValueSpec { None, Computed, Whole(u8), EachPair, Suffix(u8), Patch(u8) }
// WithOption: only where an argument from argv[3] on is that word (SET ... GET). A Suffix
// or Patch write needs the old value too and is counted at its owner.
pub enum ReadSpec { None, Value, WithOption(&'static [u8]) }
// Fixed: a shape bounded before the command runs, its bound in the server's limits.
// Value, Values, Documents: read from one key, from several, from documents. OwnResult: a
// write's old value or what it made. Argv: the command's own argument. Enumeration: names.
// Confirmation: a frame a channel. Generated: text of the server's state. Page: INF.QL's.
// Only a row that can answer more than a fixed shape builds as streamed.
pub enum ReplyClass { Fixed(FixedShape), Value, Values, Documents, Enumeration, OwnResult,
    Argv, Confirmation, Generated, Page }
pub enum FixedShape { Status, Count, Toggle, Number, Integer, Notice }
pub fn lookup(name: &[u8]) -> Option<&'static CommandMeta>;  // perfect hash over
    // bit-5-cleared words with the length mixed in; the probed entry's length is
    // compared, then its bytes with only the letters' case ignored
    // 2026-10-31 note: lookup(x) is Some exactly when x equals a registry name under
    // ASCII case folding of letters: the same length, and byte for byte equal with
    // a-z read as A-Z. A longer spelling whose added bytes fold to zero, and a
    // non-letter byte changed in bit 5 alone, are unknown commands.
pub fn extract_keys<'v, 'a>(meta: &CommandMeta, argv: &'v ArgvRef<'a>) -> KeyIter<'v, 'a>;
pub fn key_spec(meta: &CommandMeta, subcommand: Option<&[u8]>) -> KeySpec;
    // ADR-0104: the routing truth — `meta.keys`, or the subcommand-scoped row
    // (`DEBUG OBJECT <key>` → SECOND; other DEBUG subcommands → NONE). Every
    // key-position consumer reads this, never `meta.keys` directly.
pub fn arity_ok(meta: &CommandMeta, argc: usize) -> bool;
```

### 5b. `inf-simd` (implemented — salvage layer)

```rust
pub fn swar_parse_int(buf: &[u8]) -> Option<(i64, usize)>;  // vortex-proto port, verbatim
pub fn scan_crlf(buf: &[u8]) -> CrlfPositions;   // SSE2/AVX2 ported; NEON path new (stable Rust)
pub fn find_crlf(buf: &[u8], from: usize) -> Option<usize>;
pub fn scalar_scan_crlf(buf: &[u8]) -> CrlfPositions;       // the proptest oracle
```

## 6. `inf-store` — records, index, ops, router (implemented — the code is the spec)

> **Accepted 2026-09-24, implementation open — ADR-0161:** fallible store
> construction and prepared materialization replaces the allocating
> Arena/CellStore constructors and implicit Keyspace materializers shown
> in this historical sketch. Checked plans and private owners prepare
> children, destination and cleanup capacity before one allocation-free
> publication; installed lookup cannot allocate. A replacement holds the
> old owners' cleanup slots and all new backing before one atomic swap,
> and a clear admits its empty representation and cleanup headroom with
> the store's capacity, never allocating after it releases the old
> contents. LFU sketches are prepared before the policy is published; a
> refusal keeps the old policy. Boot picks each tier's recovery life (the
> named files' greatest end, or a fresh life) before it builds that tier's one
> table. A store resource refusal answers `-OOM store reservation refused`
> and changes neither the command's effects nor the connection's selection
> (ADR-0161 D3–D5, ADR-0172 D3). SELECT publishes its binding only after
> preparation succeeds. The signatures below are the implemented shape;
> the replacement above is not built.

> **Accepted 2026-12-09, implementation open — ADR-0225:** the MANIFEST named
> here is read as the root from N1.1's first story.

> Deviations from the original sketch: the "8 B fixed" header is honored
> by narrowing `version` to **u24** (the sketch's field list summed to 72
> bits — it never fit u64; the 8 B header is load-bearing: the (16 B, 64
> B) gate record lands exactly in the 88 B size class with zero slack,
> putting measured overhead at 18.7 B/key). Mutating ops return `Result<_,
> OpError>` — arena-budget exhaustion (`OutOfMemory`) is backpressure the
> command layer must surface, never a panic. `append` returns `u64`,
> `strlen` returns `u64`.

```rust
// RecordHeader v0 — layout frozen:
//   type:4 | flags:4 | klen:u8 | vlen:u24 | version:u24   (8 B fixed)
//   [expire_at_ms: u40 if TTL flag] [key bytes] [value bytes]
pub struct CellStore;
impl CellStore {
    pub fn new(cfg: StoreConfig) -> Self;
    // Every op takes `now: Nanos` (expire-on-read; deterministic — L7).
    pub fn get(&mut self, key: &[u8], now: Nanos) -> Option<&[u8]>;
    pub fn set(&mut self, key: &[u8], value: &[u8], opts: SetOptions, now: Nanos)
        -> Result<SetOutcome, OpError>;
    pub fn del(&mut self, key: &[u8], now: Nanos) -> bool;
    pub fn exists(&mut self, key: &[u8], now: Nanos) -> bool;
    pub fn incr_by(&mut self, key: &[u8], delta: i64, now: Nanos) -> Result<i64, OpError>;
    pub fn append(&mut self, key: &[u8], tail: &[u8], now: Nanos) -> Result<u64, OpError>;
    pub fn strlen(&mut self, key: &[u8], now: Nanos) -> u64;
    pub fn getdel(&mut self, key: &[u8], now: Nanos) -> Option<Vec<u8>>;
    pub fn expire(&mut self, key: &[u8], at: Option<Nanos>, cond: ExpireCond, now: Nanos) -> bool;
    pub fn ttl(&mut self, key: &[u8], now: Nanos) -> Ttl;   // enum: Missing | NoExpiry | Ms(u64)
    pub fn type_of(&mut self, key: &[u8], now: Nanos) -> Option<TypeTag>;
    pub fn len(&self) -> usize;
    pub fn report(&self) -> MemoryReport;   // per-domain, byte-exact (L5)
}
pub struct SetOptions { pub cond: SetCond /* Always|IfAbsent|IfPresent */,
                        pub expire: SetExpire /* Keep|Clear|At(Nanos) */, pub get_old: bool }
pub enum SetOutcome { Applied { old: Option<Vec<u8>> }, Skipped { old: Option<Vec<u8>> } }
pub enum OpError { NotInt, Overflow, OutOfMemory, TooLarge }
pub enum ExpireCond { Always, IfNoExpiry, IfHasExpiry, IfGreater, IfLess } // EXPIRE NX/XX/GT/LT

// Batch prefetch pipeline (L3/L4) — hash+prefetch a parse batch, then execute.
// get_many is the full prefetch pipeline (probe-prefetch → candidate →
// record-prefetch → verify); it is OPT-IN per ADR-0005 (the +25% A/B gate
// missed on the bare-loop bench: +12.5%; end-to-end retest at S21).
impl CellStore {
    pub fn prefetch(&self, key_hash: u64);
    // M3-S20 / ADR-0044 additive extension: after record-line prefetch,
    // hint the first tape lines of a live JsonDoc fingerprint candidate.
    // Hint-only: exact-key verification remains in EXECUTE.
    pub fn prefetch_doc_root(&self, key_hash: u64);
    pub fn hash_key(key: &[u8]) -> u64;
    pub fn get_with_hash(&mut self, key: &[u8], hash: u64, now: Nanos) -> Option<&[u8]>;
    pub fn get_many(&mut self, keys: &[&[u8]], now: Nanos, out: impl FnMut(usize, Option<&[u8]>));
    pub fn probe_groups(&self, key: &[u8]) -> usize;   // diagnostics (histogram artifact)
}

// Slot router:
pub struct SlotRouter;
impl SlotRouter {
    pub fn new_contiguous(cells: u16) -> Self;             // static ranges (M0 topology)
    pub fn slot_of(key: &[u8]) -> KeySlot;                 // crc16(hashtag(key)) % 16384
    pub fn cell_of(&self, slot: KeySlot) -> CellId;
    pub fn is_local(&self, key: &[u8], cell: CellId) -> bool;
}
```

> **ADR-0224:** the methods above that free, move or edit a stored
> body, the reads that reap (`get`, `exists`, `strlen`, `ttl`, `type_of`,
> `get_with_hash`, `get_many`) and every other `&mut self` method are
> `StoreMut<'_>`'s, names and arguments unchanged. `Keyspace::lend(Lent)`
> lends a store with its cell's hold table and its cell's other stores
> (`db_mut(n)` and `ns_store_mut(id)` are its two arms); `StoreMut`
> dereferences to `&CellStore` and has no `DerefMut`. A bare `CellStore`
> is built and reports as before. Open: a version a reader holds leaves
> its store's `report` at its retirement (ADR-0212 OD-13).

## 6b. `inf-server` — command execution (M0-S15; implemented core; pending changes marked)

> **Accepted 2026-09-22, implementation open — ADR-0150:** bounded,
> resumable reply emission replaces complete-buffer production replies
> with an admitted `ReplyPlan`: a proven bounded inline result or a
> continuation. It also replaces §6c's whole-reply observer input with
> bounded begin/chunk/end or abort events. Existing buffered writer
> rollback remains for bounded callers; streaming JSON measures its
> immutable source before publishing headers. A reply grant is reserved
> before the command's effects, and a result of unknown size never
> upgrades its grant after a mutation. An array header fixes the
> cardinality; each bulk header is measured from the same immutable source
> emission reads; an I/O failure after output starts closes the connection
> rather than send a partial reply. Command and effect order, argv order
> and PUBLISH's reply before its self-push stay. A stream frees its slot
> only when every custody is terminal, and a waiter's drop is not a
> cancellation acknowledgement (ADR-0150 D1, D2, D4, D5). These
> replacements are not built; the sketches below are the implemented
> execution and observer interfaces.

> **ADR-0249 (2026-12-23) supersedes ADR-0229 whole; implementation open:** ADR-0229 supersedes
> ADR-0212 whole, and that ADR-0150; ADR-0249 restates the note above. A command reserves its
> reply's room in its connection's reply account before its first effect,
> one receiver of one chunk for each reply that is not a fixed shape, and
> stays unexecuted while that does not fit. A cap may release the stream
> of a read-only command; it never releases the reply of a command that
> is not read-only (ADR-0249 D1, D2, D8, D9). Built: the account in two
> columns, a connection's replies and the messages it is sent, so a command
> waits behind its own connection's unread replies and never behind a
> message, and each message meets the output limit where it is charged,
> 32 MiB where its class sets none (D10); and the receivers of a command
> whose reply is gathered from other cells. One that lists, and an `INF.QL`
> page, takes a receiver for every part before its first leg runs, or waits
> holding none; one that folds its legs into one reply takes what fits and
> sends no leg without a receiver (ADR-0249 D8).

> **ADR-0190 (2026-10-29):** `execute` and
> `execute_slices` take `out: &mut ReplyBuf` in place of
> `&mut Vec<u8>`, as does every reply parameter of the crate (none is
> generic; an owned open reply lends its `ReplyBuf` through `reply()`);
> a writer of several replies, the parse stage's batch or the drain,
> holds a `ReplyStream` and opens one reply per command. Every reply the
> plane holds, forwards or gathers is
> an `OwnedReply`: the caller reads `outcome()` after `execute` returns,
> and no site of `inf-server` decides success or failure from a reply's
> first byte, prefix or length: the `KEYS` and `SCAN` programs read each
> leg's outcome first, as `PUBSUB CHANNELS` does. A write stages its
> durable effects only when its reply's outcome is `Success`, or the
> command stages despite an
> error, through one function. A fan's refused leg (`Err(code)`) is the
> fan's failure, never `+OK`, rendered with one text. Every command
> writes at least one top-level frame; its outcome is the frame at the
> reply's start. Pub/sub confirmations are one frame per name and RESP3
> pushes follow a reply (Redis's shapes); one frame per case is the
> compat oracle's assertion, not a rule of this seam.
> `scripts/check-reply-outcome.sh` refuses a first-byte or prefix
> comparison in production `crates/inf-server/src`; a sanctioned site
> carries `reply-outcome-allow: <reason>`. Outside the functions that
> set and read a reply's tag, it also refuses a path through `Outcome`
> to anything but a non-reply variant (`Ok`, `Int`, `Nil`, `Bool`,
> `Err`), a path through `ReplyOutcome`, and another name for either
> enum; no marker sanctions one. The sketch below is the shape
> (ADR-0190 D2, D4, A2).

> **ADR-0190 A1 (2026-10-30):** `execute` and
> every reply parameter take `out: &mut ReplyBuf`, with no lifetime;
> the parse stage's batch holds the connection's `ReplyStream` and the
> drain the owner's reply scratch, each opening one reply per command
> it runs. The `KEYS` and `SCAN`
> programs read each leg's outcome first, as `PUBSUB CHANNELS` does: an
> `Error` leg is the reply, untouched; a `Success` leg without its
> header answers `ERR cross-cell program reply malformed`.

```rust
pub struct ConnCx { pub proto: Protocol, pub id: u64 }   // HELLO state
/// One parsed command → store ops → RESP2/3 reply bytes. All commands
/// enter through the inf-wire registry (lookup → arity → key spec).
pub fn execute(argv: &ArgvRef<'_>, store: &mut CellStore, cx: &mut ConnCx,
               now: Nanos, out: &mut ReplyBuf);
```

Reply bytes are oracle-pinned by the compat harness (`tests/compat`):
132 byte-exact cases vs real Redis 8.0.5; documented deviations:
`HELLO`/`INFO`/`COMMAND` payloads, `SET … EXAT/PXAT` (wall-clock timebase
arrives with the node), keys > 255 B / values > 16 MiB − 1 (record v0
bounds: a write naming one answers the typed error `ERR key or value
exceeds InfinityDB M0 record bounds`; a read or delete treats such a key
as absent — nil, `0`, `none`, `-2` — since no write can have stored it;
made precise 2026-09-16 when the simulator's independent model read the
sentence as "typed error on every command").

## 6c. `inf-server` — node assembly (M0 E6/E7 substrate; implemented)

> **Accepted 2026-10-29, built — ADR-0123 A2:** a connection slot is one
> of four states, `Active`, `Flushing`, `Closing` and `Draining`; the
> vacant slab entry is outside them. A close of the flush shape (`QUIT`, a
> protocol error, the stop's mark) moves an `Active` slot to `Flushing`:
> nothing read after the mark is parsed, the replies of the commands read
> before it are sent, and the descriptor closes once they are. An
> immediate close (`timeout`, `CLIENT KILL`, the output cap) closes the
> slot at once. The queue runs to its end at every close but for the
> commands behind a `QUIT`, inline or queued, which never run: at
> `Closed` the queue, the connection's execution state and its pump move
> into `Draining`, and the local registries drop the connection when the
> pump reads its queue empty, after its last command. The output buffer
> and the descriptor exist only in `Active` and `Flushing`, so no reply
> byte reaches a closed socket. The output buffer is private to the
> connection's own file, so its writers are its methods, each answering from
> the slot's state: the pump's reply (an owner-local publisher's own frames
> among them), a subscribe-family command's confirm step, a push to a
> connection the delivery lists name, a remote publisher's own frames, and
> the stream lent to the parse while the pump owes nothing (ADR-0248 D1).
> A `Closing` slot whose names still count keeps its `Close` op, which goes
> out once they stopped (ADR-0196 A2).

> **Accepted 2026-10-30, built — ADR-0196 and its A1:** the bytes a
> connection read before its end of stream run in whatever state parses
> them: the reader outlives `Closed`, in `Draining`, until it holds no
> bytes, and `QUIT` or a protocol error ends it in every state. The
> peer's end of stream is a mark of the flush shape that keeps the
> reader, so the commands read before it run and are answered and the
> descriptor closes once their replies are sent; only a receive or send
> error is the peer gone, and then the commands run unanswered. After the
> mark a slot takes only what the commands read before it owe: a
> `Flushing` slot is written no published message, and it counts as a
> receiver until the server reads its end of stream. Redis frees a client
> when it reads its end of stream; the compatibility matrix's `QUIT` and
> `CLIENT` rows state the differences (ADR-0196 D6, A1.6).

> **ADR-0249 D5:** under
> `inf-server`'s `test-support` feature alone, `PlaneObserver` gains
> `on_retained(&mut self, cell: CellId, step: RetainedStep, batch:
> &[RetainedEffect], read: &RetainedRead)`, its default body empty, and
> `RetainedEffect` and `RetainedRead` exist only there. In every build
> `RetainedStep` names the engine step a batch belongs to: a command on
> its owner cell, a stream's FABRIC-IN step (a `Next` or a `Cancel`), the
> serve at the send, MAINTAIN's expiry slice, eviction slice and release
> turn, and the rest of a loop iteration; a namespace drop, a tiered
> staged apply and a boot replay arm no log until their step is added.
> The plane holds its observer as `Observed<O>`, whose `execute`, `stream`
> and `retained` take the step their call site names and are the only way
> to the observer. Under the feature each drains the cell's effect log
> before the event it forwards; without it each forwards with no drain
> (ADR-0249 D5).

```rust
/// One cell's complete data plane over any BackendDriver (uring in
/// infinityd, kqueue dev tier, SimDriver in inf-sim). Conn slab keyed
/// {slot:24, gen:32} (the completion-token model); local commands execute
/// synchronously (L6 fast path); remote-key commands run on a
/// per-connection ordered pump future (FabricGate replies, WaitList credit
/// backpressure, parse stopped and RecvDisarm at 1024 queued or 1 MiB). Cross-cell = whole-argv
/// Op::Apply returning raw RESP bytes; DEL/EXISTS split per key (typed Int).
pub struct ServerPlane<O: PlaneObserver + 'static = NoopObserver>;
impl ServerPlane<O> {
    pub fn new(cell: CellId, cells: u16, listener: RawFd, store: CellStore,
               fabric: CellFabric, node: Rc<NodeInfo>, observer: O,
               route_local_only: bool) -> Self;   // route_local_only = routing-penalty A/B leg
    pub fn connections(&self) -> usize;
    pub fn suspended(&self) -> usize;             // sim quiescence probe
}

/// Apply-point hook: local execution + the owner side of remote Apply.
/// inf-sim's linearizability oracle consumes this; production observer is
/// a no-op that monomorphizes away. `scope` names the store the command
/// addressed (ADR-0105: `Db(db)` | `Ns(id)` | `Unavailable`, as the
/// connection stood when the command executed) so the replay model applies
/// the same argv to the same store.
pub trait PlaneObserver {
    fn on_execute(&mut self, cell: CellId, origin: ExecOrigin, scope: ExecScope,
                  argv: &[&[u8]], reply: &[u8], now: Nanos);
    // A reply answered as a stream (ADR-0249 D2, D4): its Begin in place of
    // on_execute, its chunks in order, then its End or Abort. Required.
    fn on_stream(&mut self, cell: CellId, event: StreamEvent<'_>);
    #[cfg(feature = "test-support")]                      // ADR-0249 D5
    fn on_retained(&mut self, cell: CellId, step: RetainedStep,
                   batch: &[RetainedEffect], read: &RetainedRead) {}
}
pub enum StreamEvent<'a> {
    Begin { stream: StreamId, origin: ExecOrigin, scope: ExecScope,
            argv: &'a [&'a [u8]], length_bytes: u64, now: Nanos },
    Chunk { stream: StreamId, bytes: &'a [u8] },  // one step's chunk
    End { stream: StreamId },                     // the frame is whole
    Abort { stream: StreamId },  // Cancel, source lost, or a cap took its slot
}
/// Quiescence content fold (ADR-0105): every live `(scope, key, value,
/// expiry deadline)` over the numbered dbs and the memory / flat-durable
/// named namespaces, through the store's checkpoint walk; tiered
/// namespaces are skipped and counted. `ServerPlane::fold_live_entries`
/// is the node side; the sim runs the same function on its model.
pub fn fold_live_entries(ks: &mut Keyspace, now: Nanos,
                         emit: impl FnMut(ExecScope, &[u8], &[u8], Option<u64>)) -> usize;

/// INFO-visible node stats (S19): frozen tripwire snapshot + raw lifetime
/// counters (scrapers diff two snapshots for under-load ratios) + memory
/// attribution domains the store can't see.
pub struct NodeInfo { /* Cells: tripwires, raw_counters, wire_buffers_bytes,
                         conn_state_bytes, connections, recv_dropped,
                         fabric_rtt_p50_ns, cell, cells */ }
```

**Cap census extension note (ADR-0163 D2, ADR-0154 D1, ADR-0189 D4):**
`ServerPlane::new(cell, cells, listener, seed, fabric, node, observer,
route_local_only)` builds the cell's cap census
(`inf_foundation::bounded::CapCensus`) with its `cell`; then, on that census,
the keyspace it serves from `seed` (`KeyspaceSeed::build`, the keyspace's one
builder: `Cataloged` from the boot catalog, `Uncataloged` from a host's
namespace specs), so every capped store of the cell registers on that census;
then the cell's `TimerSet` and the server's timer owners
(`ServerTimers::build`, their one constructor); and only then writes `node`
(the cell, the cell count and `NodeInfo::cap_census`). The plane keeps the
owners and returns the set. It returns `Result<(ServerPlane, ServeMark,
TimerSet), PlaneBuildError>`: `PlaneBuildError::Seed(NsError)` when the seed
is refused (a catalog the seeding refuses, a spec refused, or a seeded
table's build refused) and `PlaneBuildError::Timers(TimerAssemblyError)` when
the timer assembly is. Either refusal returns no plane and writes nothing to
`node`, and what was built drops with the census while it assembles.
`CellLoop::new(driver, clock, pool,
config, serve_mark, timer_set)` takes that mark and set and consumes the mark
as its first `run_iteration` begins, so every step before it is the cell's
assembly. The mark is a token the census mints once, never `Clone`: a census
is marked at most once. `NodeInfo::cap_census` holds the census for the
cell's readers.

`inf-runtime::net` (assembly helpers, keeps bins `forbid(unsafe_code)`):
`listen_reuseport(port) -> TcpListener` · `bound_port` ·
`pin_current_thread(core)`. `CellLoop` additionally exposes
`counters() -> [u64; 6]` (raw submits/sqes/cqes/iterations/commands/fabric)
— tripwire ratios are computed from windowed deltas, lifetime ratios
include idle parks.

**ADR-0136 (2026-09-17):** `NodeInfo::loop_snapshot` is a
cell-owned on-demand snapshot. The assembly calls
`capture_if_requested(iteration_histogram(), counters())` after each
iteration. It copies only on request into reusable storage. Explicit
`INFO server loophist` returns schema 1, cell/cells/run_id and either
`loop_histogram_pending:1` or `loop_histogram_samples`,
`loop_histogram_iterations`, `loop_histogram_submits`,
`loop_histogram_sqes`, `loop_histogram_counts` (1920 comma-separated
cumulative u64 counts, 32 sub-buckets/octave). It also requests the next
iteration-boundary snapshot. Ordinary INFO/all does not select this section.

The scraper retains a connection per cell and requires a newer sample
count after requesting each snapshot. Pairs must share cell/node identity,
have complete monotone buckets and counters, and contain samples and
submissions. Gate-run computes integer-rank p99.9 from bucket differences
around each pipelined load call, including warmup/drain and scrape RTTs;
the maximum across cells and replicates binds the unchanged <500 µs gate.
Bucket upper bounds conservatively round the result. Lifetime
`loop_iter_p999_us` remains diagnostic only; subtracting percentiles is
invalid. Raw snapshot pairs and per-window sample counts are retained in
the report; malformed, empty or stale windows are errors in either tier.

`LogHistogram` adds `BUCKET_COUNT`, `bucket_counts()`,
`bucket_upper_bound(index) -> Option<u64>` and allocation-free
`copy_from(&LogHistogram)` for this scrape. The schema's decimal list is
at most 40319 bytes; the benchmark bounds the entire reply at 64 KiB,
refuses duplicate fields, and fuzzes the decoder with `loop_histogram`.
`INFO tripwires:loop_snapshot_bytes` attributes the added bucket storage
(0 before a scrape, 15360 B after); it does not change the data maxmemory
policy, like the existing render-only pool gauges.

## 7. Tripwire counter set (`inf-foundation::tripwire`) — names frozen

**ADR-0137 (2026-09-17):** benchmark `ops` and `ops_per_sec`
count successful measured replies only; `errors` includes BUSY refusals.
Success and error latencies have separate histograms. `warmup_errors` is
separate from measured counts. Every M0/M1/M2 native load leg, fill and
generator probe refuses errors (including warmup) before accepting a gate
measurement. This changes instrument semantics, not numeric thresholds.

`sqes_per_submit` · `cqes_per_reap` · `cmds_per_iter` · `fabric_msgs_per_batch`
· `loop_iter_p999_us` · memory domains: `records_live_bytes`,
`records_slack_bytes`, `index_bytes`, `wire_buffers_bytes`, `conn_state_bytes`,
`process_rss`. `conn_state_bytes` is a lap old: MAINTAIN reads each connection
once in 100 ms (`CONN_LAP_PERIOD`), a slice a turn, and the gauge is the sum of
the last lap that ended, 0 before the first.

---

**M1 extension note (2026-06-12, ADR-0008):** the registry grew to 57
commands through its designed growth point (two-word perfect hash,
`MAX_NAME_LEN = 16`, 256 buckets — internal detail; `CommandMeta`/`lookup`
shapes unchanged). Additive deltas: `OpError` + `NotFloat | NanOrInf`;
`MemoryReport` + `wheel_bytes` (the M1-S04 TTL-wheel attribution domain);
`KeySpec::{TWO, PAIRS, SECOND}`; `NodeInfo` + wall-clock anchor / RNG state /
client registry / CONFIG store; new `inf-store` inherent methods for the
M1-E1 ops and `expire_tick` (M1-E2). Deadlines past the u40-ms record bound
now clamp (previously a latent panic; ADR-0008).

**M1-S04 expiry schedule note (2026-09-30, ADR-0008 A1):** one wheel node
per key hash with a deadline, and a key the node budget refuses is swept,
never left to lazy expiry. All deltas additive. `StoreConfig` +
`wheel_nodes_max` (`WheelNodesMax`, checked against `WHEEL_NODES_MAX`;
tests and the simulator lower it). `ExpiryBudget` + `max_sweep_slots` (one
keyspace-wide sweep budget per slice) and `ExpiryBudget::UNBOUNDED`.
`ExpiryStats` + `fired` (the unit of `max_fires`), `refiled`, `swept`,
`sweep_slots`, `sweep` (`SweepState`), `sweep_stop` (`SweepStop`),
`tombstones` and `fires_charged()` (fires plus sweep reaps: what a slice
spends of its fire budget). `StoreStats` + `expired_swept`,
`wheel_refiled`, `sweep_passes_voided`, `expiry_alias_over` and the
`wheel_tombstones` gauge. `MemoryReport` + `wheel_live_bytes` (nodes in use,
the pressure comparable's wheel term; `wheel_bytes` stays the resident
attribution). `Index::rebuilds`; `CellStore::expiry_settled` and
`Keyspace::expiry_settled` (the frozen-time drain predicate). New `limits`
rows: `WHEEL_NODES_MAX`, `WHEEL_MEMBER_SHARDS`,
`EXPIRY_SWEEP_SLOTS_PER_SLICE`, `EXPIRY_SWEEP_CHUNK_SLOTS`,
`WHEEL_TOMBSTONES_MAX`.

**M1-E3/E4 extension note (2026-06-12, ADR-0009):** two frozen signatures
changed shape — `execute(...)` and `ServerPlane::new(...)` now take
`inf_store::Keyspace` (one cell's slice of every namespace: 16 lazily
materialized default dbs + named-ns registry + pressure driver) instead of
`CellStore`, whose own frozen method set was unchanged behind
`Keyspace::db_mut(n)` at M1. §6's replacement of that implicit
construction crossing (ADR-0161) is not built. `ConnCx` gains `db: u16`.
Additive deltas: registry 57 → 58 (`INF.NS`); `CmdFlags::DENYOOM` (the
M1-S07 OOM gate enters through metadata); `MemoryReport` +
`evict_bytes`; `StoreStats` + `evicted_keys`; `StoreConfig` +
`evict_seed`; new `inf-store` types `Keyspace` / `PressureConfig` /
`EvictBudget` / `EvictionPolicy` / `EvictStats` / `NsMode` / `NsSpec` /
`NsError`; `Index::live_walk` (read-only clock-hand iteration). The
fabric codec is unchanged; `Op::Apply`'s `cmd` byte packs
`{db:4 | proto:4}` (old encodings decode as db 0). The record header's
two spare flag bits became the CLOCK reference counter (layout
untouched; ADR-0009).

**M1-E5 extension note (2026-06-12; ADR-0248):** all deltas additive. The
registry grew 58 → 64 (SUBSCRIBE/UNSUBSCRIBE/PSUBSCRIBE/PUNSUBSCRIBE/
PUBLISH/PUBSUB; channels are not keys — `KeySpec::NONE`); the perfect-hash
multipliers were re-searched (the build's collision proof fired as
designed). `RespWriter` + `push_header` (RESP3 push / RESP2 array).
`ConnCx` + `subscriptions` (subscription state, the ADR-0009 `db`
pattern): the connection's channels and patterns, one bounded set ordered by
the names' bytes, each name `Reserved` or `Confirmed`, its counts and bytes
kept and never summed (ADR-0248 D8). A name is found, gained and ended in
O(log S). What the set makes the node hold is at most
`CONN_SUBSCRIPTION_BYTES_MAX`, 64 MiB by a fixed charge a name: a
`SUBSCRIBE` or `PSUBSCRIBE` past it answers `-ERR subscription limit
reached` whole, before any name changes. A bare `UNSUBSCRIBE` or
`PUNSUBSCRIBE` confirms in the order of the names' bytes. `NodeInfo` + pub/sub gauges/counters and
`client_output_buffer_limit_disconnections`. CONFIG store +
`client-output-buffer-limit` (class-triple merge kind). The fabric codec is
unchanged: the pub/sub fan-out vocabulary (`INF.PUB`/`INF.PUBFAN`/
`INF.SUBD`/`INF.PUBSUB`) rides `Op::Apply` as unregistered argv programs
intercepted by the plane ahead of `execute` — invisible to clients,
reserved names for the fabric (ADR-0248 D7). `INF.PUBSUB NUMSUB name…` (1 to
64 names) asks every cell for its counts: an array of one integer a name, the
connections of the name's delivery list there that a `PUBLISH` run at that
step counts. The asking cell sums them, one leg out a peer, each distinct
name once; a leg that is not exactly the counts asked is the reply's error.
A cell keeps a name's count as its list's length less the members no
`PUBLISH` counts, moved by the one step of a slot, the confirm step and the
close path's removal (ADR-0248 D4). `INF.PUBSUB LIVE <c|p> <from>
[<pattern>]` asks every cell for a page of its own live names, channels or
patterns, a name live where that count is above 0: `from` is `-`, the first
name, or `(` and a name, after it. The answer is an array: the name the walk
stopped at, or null at its end, then the live names it met that match the
pattern, strictly ascending. A page visits at most `LIVE_PAGE_NAMES` (256)
names, listed or not, and `LIVE_PAGE_BYTES` (32 KiB) of them past its first,
and the walk goes on by name, so a change of the set between two pages
neither repeats nor passes a name that stands. The asking cell reads its own
pages in place, its asker's names among them where that one's own `PUBLISH`
alone counts it, one list's page a turn of the cell where no leg is out, has
one page out a peer, asked once the last is spent, and merges by name:
`CHANNELS` lists each name once in the order of the names' bytes, `NUMPAT`
counts them. A pattern past `LIVE_LEG_PATTERN_BYTES` (32 KiB) is in no leg:
the asking cell matches it against each name it merges. A page that fails, or
whose names do not ascend from `from`, is the reply's error, never a shorter
list (ADR-0248 D4, D5, D14). The cells are read at different instants: a name
handed from one cell's subscriber to another's inside the command can be
missed. The routing index answers the fan and `INFO stats`' `pubsub_channels`
and `pubsub_patterns` alone (ADR-0248 D12). **ADR-0101 (2026-09-01):**
`INF.PUB`
and the owner's `INF.PUBFAN` leg *to the origin cell* carry two optional
trailing arguments — the publisher tag `conn seq` (the origin's packed
connection key and its remote-publish sequence, decimal, opaque to the
owner) — present iff the publishing connection holds a subscription. The
tagged leg stashes the publisher's own frames on that connection; the pump
emits them right after the count reply, so the remote-owner arm now
matches Redis's reply-then-push order. Every other leg keeps the three-arg
form; the codec is untouched. **ADR-0248 D1:** each
subscribe-family command takes effect in one step at its place in the
pipeline, as Redis runs it. The four are connection-state barriers on the
pump: one runs only when its connection is owed no earlier reply. A
`SUBSCRIBE` or `PSUBSCRIBE` gains its names in the context and in the cell's
reserved set, where a fan neither writes nor counts it, awaits its 0→1
deltas' acks, and then, in one step, enters the delivery lists and writes
its confirmations. An `UNSUBSCRIBE` or `PUNSUBSCRIBE` leaves the lists and
writes its confirmations in one step, then ships its 1→0 deltas and awaits
their acks before the next command. A cell's 0→1 and 1→0 of a name are
judged over its delivery list and its reserved set together, so no 1→0 ships
while a reservation stands. Each is a set of connections ordered by key, so a
connection joins, leaves and is found in O(log R) (ADR-0248 D3). A closed
connection's names leave them `SUBSCRIPTION_SLICE_NAMES` (1,024) a step: the
first step where its queue is read empty, each later one once the last one's
1→0 deltas are acknowledged, on a later turn of the cell, one connection a
turn and one more for each 1,024 names the cell's connections gained in it
(ADR-0248 D1). Its slot stopped counting for `PUBLISH` and `NUMSUB`
before the first. A bare `UNSUBSCRIBE` or `PUNSUBSCRIBE` runs in the same
slices, each one its rule whole, on the same turns: between two a push may
reach the connection for a name not yet ended, never for one ended.
A subscribe-family command's confirmations are replies, and each step takes
the receivers they fill before its first effect (ADR-0249 D2, D8): a command
whose confirmations pass the connection's reply account (2 MiB up to 32
cells) runs as many names a step as the account holds, each step its rule
whole, and a step whose receivers do not fit waits for the client's read, a
bare form's slice before it waits for its turn. A
delivery target's push is written at once, ahead of any later command's
reply. `INFO stats` carries
`pubsub_barrier_holds` (subscribe-family commands the barrier held) and
`pubsub_reserved_skips` (publishes that met a reservation), each also with a
`_cell` suffix for the cell that answers. `pubsub_sums_scope` says what the
two cover, as `memory_scope` does for `# Memory`: `node`, every cell's counts,
a peer's as of its last publication, at most 64 of its turns old.

**Linux-validation note (updated 2026-06-11):** the io_uring backend is now
exercised on real Linux (kernel 7.0): conformance suite green in probed
(multishot + provided buffers) and `INF_URING_FORCE_DEGRADED` modes, 1M-cycle
lifecycle storms reconcile in both, and the S04 echo gate passes ×30+.
The first live run found and fixed three driver bugs. Still pending: the
5.15/6.1 kernel-matrix CI legs and the reference-box gate campaign (S21).


## M1-S02 move primitives — ADR-0110 amendment (2026-09-05)

The registered internal commands retain their two-argument forms and add:

- `INF.PEEK key ABS`: non-destructive string snapshot `[value, unix_expiry_ms]`,
  expiry `-1` for persistent, null array for missing, WRONGTYPE for non-string.
- `INF.TAKE key IF value unix_expiry_ms`: integer 1 if bytes and absolute
  expiry both match and the owning cell deletes synchronously, otherwise 0.
  Deadlines accept `-1` or a nonnegative signed 64-bit millisecond timestamp.
  Bad shape/options/deadlines return a typed error before any mutation.

The cross-cell string move runs snapshot → SET [PXAT] [NX] → conditional
cleanup; COPY omits cleanup. Only exact `+OK` authorizes deletion, and the
comparison/removal shares one execution instant. A refused put preserves the
source; refused/failed cleanup can retain a copy and reports failure. Independent
expiry/eviction/writes keep their effects; identical-content ABA is not detected.
No borrowed store state crosses suspension; Apply/RESP codecs and persisted
formats are unchanged. Full atomicity stays M6; named-namespace cross-owner
moves retain ADR-0015's refusal. One additional bounded source leg, no shared
state and no change to ordinary GET/SET paths (Correctness-only).

ADR-0110 first amendment (2026-09-07): snapshots require exact framing,
checked length arithmetic and no trailing bytes. `INF.PEEK key ABS NOSTATS`
and conditional TAKE omit client hit/miss counters; COPY retains counted ABS.
`StoreMut::peek_str` keeps string type checks and expiry/access resolution
without those counters. The SET builder represents optional expiry with an
`Option`, and accepts zero from injected anchors. Changed-source cleanup
returns `-BUSY source changed during cross-cell move; destination may contain
a copy`; RENAMENX retry may return `:0` against that copy. The hidden
`parse_take_reply` export exists for direct decoder fuzzing.

ADR-0110 third amendment (2026-09-08): a third registered internal
command, `INF.PUT key value unix_expiry_ms [NX]` — the RENAME/RENAMENX
destination leg. Registry flags are RENAME's (`write`, no `denyoom`); the put
is `StoreMut::set` (store bounds typed, arena exhaustion answers OOM, any
type at the destination is overwritten as RENAME does); the deadline is `-1`
or a positive Unix-ms timestamp (otherwise `ERR invalid move snapshot
deadline`, before any mutation); replies are SET's (`+OK`, null on a refused
NX). The move runs snapshot → `INF.PUT … [NX]` → conditional cleanup for the
renames; COPY keeps `SET [PXAT] [NX]` and therefore COPY's `denyoom`. Deadline
arithmetic at the command seam is ADR-0111: every expire argument is decided
in i64 Unix milliseconds exactly as Redis decides it, and every accepted
instant saturates into the record's u40-ms bound (`inf_store::MAX_EXPIRE_MS`,
`inf_store::saturating_deadline` — now public); the ADR-0008 clamp is the
declared deviation for read-backs of a saturated deadline. An instant before
the internal clock's origin has no u40 deadline and is never clamped onto
the origin, where it would read as live for that millisecond (ADR-0111 A1):
it converts to `inf_store::InternalDeadline::BeforeOrigin`, expired at every
reading of the clock, and each store write that receives it leaves no key —
`SET`'s overwrite is a delete, `GETEX` answers and then deletes, the `EXPIRE`
family deletes, replay deletes. Two frozen shapes of §6 changed with it:
`StoreMut::expire` takes `Option<InternalDeadline>` where it took
`Option<Nanos>`, and `SetExpire` gains `BeforeOrigin`, as does `TtlUpdate`.
A declared counter deviation follows: Redis stores such a key from
`SET … EXAT`/`PXAT`, unreadable, and counts it in `INFO` `expired_keys`
when it reaps it, so its `DBSIZE` counts it until then; the engine stores
nothing and counts no expiry for it (`GETEX` and the `EXPIRE` family delete
at once and count none in either server).
