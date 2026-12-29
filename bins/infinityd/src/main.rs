//! `infinityd` — the InfinityDB node (M0 assembly): N pinned shard cells,
//! each a complete miniature database (reactor + uring/kqueue driver + wire
//! parser + executor + store slice + fabric endpoint), one `SO_REUSEPORT`
//! listener per cell (master plan §4/§5).
//!
//! Surface: flags only, no config file (anti-goal). `SIGTERM`/`SIGINT` is a
//! graceful stop (ADR-0124): every cell stops admitting, flushes and closes
//! its connections, a durable cell publishes a stop checkpoint and its
//! final sync, and the node exits 0 once every cell is drained — every
//! acked write is in the image the next boot recovers, and that boot
//! replays nothing. A cell still draining past `--shutdown-timeout-ms` ends
//! the node, exit 1, with its phase and its wait named; a node whose cells
//! cannot is ended 5 s later by `main`, exit 1, with those cells named
//! (ADR-0231 D3). A second one of the same signal terminates at once, but not
//! as a container's PID 1, where the kernel drops it.
//! `--route-local-only` is the cross-cell penalty A/B leg (§6 gate): the
//! router treats every key as local to the accepting cell.
#![forbid(unsafe_code)]
// ADR-0144 D1: a production `match` names every variant of its enum.
#![cfg_attr(
    not(test),
    deny(clippy::wildcard_enum_match_arm, clippy::match_wildcard_for_single_variants)
)]
// One thread writes the node's lines: `inf_runtime::lines`.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

use std::os::fd::IntoRawFd;
use std::rc::Rc;

mod cell_clock;
mod owner_wait;
mod supervise;

use inf_alloc::BufferPool;
use inf_fabric::{CellFabric, Mesh, MeshConfig};
use inf_foundation::time::Clock;
use inf_foundation::{CellId, KeyHasher};
use inf_runtime::limits::PARK_CEILING_MAX;
use inf_runtime::lines::{self, LINE_LATE, say};
use inf_runtime::net::{bound_port, listen_reuseport, pin_current_thread};
use inf_runtime::{BackendDriver, CellLoop, EndsOnPanic, LoopConfig, ParkCeiling};
use inf_server::{NodeInfo, NoopObserver, ServerPlane, StdSegmentFs};
use inf_store::{KeyspaceSeed, StoreConfig};

use crate::cell_clock::CellClock;

/// How often (iterations) each cell refreshes its INFO stats snapshot.
const STATS_EVERY: u64 = 1024;

/// `--cells` when the flag is absent.
const DEFAULT_CELLS: inf_foundation::CellCount = match inf_foundation::CellCount::new(4) {
    Ok(cells) => cells,
    Err(_) => panic!("four cells is a valid topology"),
};

/// The boot capacity when `--maxclients` is absent, at the default cells:
/// checked when the binary is built (ADR-0123 A1).
const DEFAULT_BOOT_CAPACITY: inf_server::BootCapacity =
    match inf_server::BootCapacity::new(inf_server::limits::MAXCLIENTS_BOOT_DEFAULT, DEFAULT_CELLS)
    {
        Ok(capacity) => capacity,
        Err(_) => panic!("the default maxclients fits the default cells"),
    };

/// The shipped fabric mesh: the three `limits` rows, checked when the binary
/// is built, so a pair the plane's check refuses fails the build.
const FABRIC_MESH: MeshConfig = match inf_server::checked_mesh_config(
    inf_server::limits::FABRIC_RING_SLOTS_PER_PEER,
    inf_server::limits::FABRIC_CREDITS_PER_PEER,
    inf_server::limits::FABRIC_PROGRESS_CREDITS_PER_PEER,
) {
    Ok(mesh) => mesh,
    Err(_) => panic!("the shipped fabric mesh fails the plane's mesh check"),
};

#[derive(Clone, Debug)]
struct Args {
    port: u16,
    /// The boot topology (ADR-0159 A1.1): checked once, at the flag.
    cells: inf_foundation::CellCount,
    /// `--maxclients` against `--cells` (ADR-0123 A1): checked once, after
    /// every flag is read, before any cell is built.
    boot_capacity: inf_server::BootCapacity,
    buffers: usize,
    buf_size: usize,
    pin_start: Option<usize>,
    pin_stride: u16,
    route_local_only: bool,
    /// `--park-us`, checked at the flag: at most `PARK_CEILING_MAX`.
    park: Option<ParkCeiling>,
    /// Durable-plane root (M2-S08/S11): `--data-dir` enables the catalog,
    /// per-cell log recovery, checkpoints, and truncation. Absent = the
    /// memory-only node (the M2-S09 zero-cost posture).
    data_dir: Option<std::path::PathBuf>,
    /// Bytes-appended checkpoint trigger (0 = manual/`INF.CKPT` only).
    ckpt_interval_bytes: u64,
    /// Segment prealloc/seal size.
    segment_bytes: u32,
    /// M4.5-S40: every accepted connection starts in this named
    /// namespace (as if it had sent `INF.NS USE`) — the opt-in for
    /// clients without a per-connection prelude. `None` = default dbs.
    conn_default_ns: Option<String>,
    /// Checked per-cell cache capacity; reservation happens before listen (ADR-0146).
    doc_path_cache_capacity: inf_server::ProgramCacheCapacity,
    /// Segment recycling (M4.5-S39b, ADR-0090 D1): covered pre-zeroed
    /// `Direct` segments kept for reuse by rename instead of unlinked —
    /// the zero-fill paid once per generation. `0` = off
    /// (`--no-segment-recycle`, the A/B baseline arm); default 1 (ADR-0090
    /// A7.2).
    segment_recycle_slots: u8,
    /// The pool wait (ADR-0090 D9): `quarter` (the default) re-checks the
    /// pool each MAINTAIN slice until the active segment is a quarter
    /// full before creating a fresh next segment; `eighth` bounds it
    /// tighter; `off` preallocates at rotation (the D9 A/B baseline arm).
    recycle_wait: inf_server::PreallocPolicy,
    /// M4.5-S37 step 1 (`bench-diagnostics` builds only): the blind-
    /// overwrite ceiling arm — unsound measurement instrument.
    #[cfg(feature = "bench-diagnostics")]
    blind_overwrite_ceiling: bool,
    /// Frames in flight per cell (M4.5-S35, ADR-0087 D1/D5 as amended
    /// 2026-08-22): `auto` (the default) derives K from the resolved
    /// barrier class — FUA → 3, FLUSH → 1 — after the class is known and
    /// before the staging ring is sized; `K` forces it for either class.
    /// The ring holds `K + 1` buffers of `--log-staging-mib` each;
    /// resident bytes are their product (the shipped FUA pairing is
    /// `3 × 4 MiB`, keeping the ≈ 4 MiB durable-record bound).
    frames_in_flight: inf_server::FramesInFlight,
    /// Log barrier class override (M4.5-S34, ADR-0086 D7): `None` reads
    /// `<data-dir>/io-properties.toml` (absent ⇒ `flush`, today's path);
    /// `Some` forces the class — the A/B arm switch. `fua` needs the
    /// probe file for its `fua_max_frame_bytes`/tripwire reference or
    /// runs on the defaults (logged).
    barrier_class: Option<inf_server::SegmentIoMode>,
    /// M4.5-S36 (ADR-0088 D6): override the probed device write model
    /// (MiB/s of the whole device; 0 = unbudgeted) — the A/B arm switch
    /// like `--barrier-class`. `None` = the probe file's model, or
    /// absent.
    device_write_mbps: Option<u64>,
    /// M4.5-S36 (ADR-0088 D2b): the frame-seal pacer — `None` = off (the
    /// shipped default: the S35 reference-box campaign did not reproduce
    /// the @256 shape it was designed for, so it is an A/B arm, not a
    /// behaviour); `Some(None)` = the probe file's `write_ops_per_s_4k_
    /// qd4` (`--seal-pace probe`); `Some(Some(n))` = `n` barriers/s per
    /// device (`--seal-pace N`).
    seal_pace: Option<Option<u64>>,
    /// M4.5-S39a (ADR-0089): the frame-fill policy on aligned segments —
    /// the hold window in µs (1 000 = the design point; 0 = off) and the
    /// on-device target in KiB (16). **Default 1 000 by the third
    /// amendment (2026-08-22):** after the second amendment reverted it
    /// (the first A/B ran at K = 3 / 2 MiB and its falsifier fired as
    /// written), the predeclared rerun at the shipping K = 1 / 4 MiB
    /// passed every clause — 8 of 8 pairs ≥ baseline, padding 10–17 % →
    /// 7–10 %, zero stalls in sixteen offered legs
    /// (`.artifacts/m4.5/review3/`).
    fill_window_us: u64,
    fill_target_kib: u32,
    /// M4.5-S43 (ADR-0092): the FLUSH-class group hold's window in µs
    /// (0 = off, the shipped default until the reference-box A/B; 250 =
    /// the measured arm). Inert on the FUA class by construction.
    flush_group_window_us: u64,
    /// M4.5-S42 (ADR-0091 D1): the device-model lifecycle. `auto` (the
    /// product): no `io-properties.toml` ⇒ probe the device now, before
    /// any cell starts, and write one; a file whose identity no longer
    /// matches the device ⇒ rename it `.stale` and probe again. `off`
    /// (the dev/test tier): absent ⇒ the FLUSH class unbudgeted, loudly;
    /// a mismatched file ⇒ refusal.
    device_probe: DeviceProbe,
    /// Seconds per probe row for the in-boot probe (1..=60; `inf
    /// probe-device` defaults to 2 — the boot pays ≈ 10 s at 1).
    probe_seconds: u64,
    /// Per-buffer log-staging capacity in MiB (M4.5-S27, ADR-0083 D3).
    /// The buffer absorbs `arrival_rate × frame-write stall`; the 4 MiB
    /// default is ~8.5 ms at 470 MB/s. With ADR-0083 D1 pacing the bound
    /// never refuses — it is a pacing point — so this is a latency/memory
    /// trade (resident = 2 × capacity × cells), and shrinking it is the
    /// deliberate way to provoke the pressure regime on a healthy device.
    /// A segment holds two buffers' frames, the recycle wait and a 4 KiB
    /// block: at the 4 MiB default `--segment-bytes` is at least 8 MiB +
    /// 4 KiB, or 10.7 MiB under the fua class with `--recycle-wait quarter`
    /// (and there a multiple of 4096), or the node refuses to start before it
    /// listens, naming the least legal segment (ADR-0221 D3).
    log_staging_mib: u32,
    /// The graceful stop's bound (ADR-0231 D3; Redis's `shutdown-timeout` is
    /// 10 s). A cell still draining past it ends the node, exit 1; past it and
    /// `STOP_GRACE_MS` `main` does, for cells that cannot.
    shutdown_timeout_ms: u64,
    /// Take a checkpoint on a graceful stop (ADR-0124 D2 step 3; the
    /// next boot then replays nothing). `off` = final sync only.
    shutdown_checkpoint: bool,
    /// Rotate accepted sockets across cells over the fabric (ADR-0128):
    /// on where the kernel does not spread a `SO_REUSEPORT` group (XNU
    /// hands every connection to one listener), off where it does.
    accept_handoff: bool,
    /// The node identity (`INFO server:run_id`, ADR-0124 D5): seeded once
    /// in `main`, the same in every cell.
    run_id: [u64; 3],
    /// M2.5-S21 A/B knob: publish staged fabric ops at the head of
    /// MAINTAIN so the hop RTT overlaps local execution.
    early_fabric_flush: bool,
    /// M2.5-S21 A/B knob: resume reply-woken pumps and publish their remote
    /// ops before PARSE+EXECUTE (the overlap-loss discriminator, ADR-0027).
    remote_first_execute: bool,
    /// M2.5 Phase-H fabric-apply staged prefetch (ADR-0030, ADR-0005
    /// shape): FABRIC-IN stages drained applies and prefetches the batch's
    /// store lines before executing. Default ON (binding A/B: penalty
    /// 58.8% -> 54.6-55.7%, anchor 1.61x -> 1.74-1.78x);
    /// `--no-fabric-apply-prefetch` is the A/B off arm.
    fabric_apply_prefetch: bool,
    /// M2.5 Phase-H parse-batch staged prefetch (ADR-0029 lever 2 / ADR-0033
    /// — the ADR-0005 shape on the parse loop's local fast path). Default ON
    /// (binding A/B: all-local 6.48/6.63M -> 7.98/8.22M, +23-27%, zero arm
    /// overlap; natural flat; anchor intact);
    /// `--no-parse-batch-prefetch` is the A/B off arm.
    parse_batch_prefetch: bool,
    /// The short dispatch path (ADR-0258): the pump tries a synchronous path
    /// per command (single-owner remote Apply, local mirror) before
    /// constructing the `dispatch_one` future. Off by default until D2's
    /// session on the reference box has read it.
    deasync_dispatch: bool,
    /// The uring driver's selections (ADR-0209 D2): the shipped config until
    /// `main` decodes the process environment, once, before any cell thread.
    #[cfg(target_os = "linux")]
    uring: inf_runtime::UringConfig,
}

/// `--device-probe auto|off` (M4.5-S42, ADR-0091 D1).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum DeviceProbe {
    Auto,
    Off,
}

impl Default for Args {
    fn default() -> Args {
        Args {
            port: 6379,
            cells: DEFAULT_CELLS,
            boot_capacity: DEFAULT_BOOT_CAPACITY,
            buffers: 4096,
            buf_size: 4096,
            pin_start: None,
            pin_stride: 2,
            route_local_only: false,
            park: None,
            data_dir: None,
            ckpt_interval_bytes: inf_server::DEFAULT_CKPT_INTERVAL_BYTES,
            segment_bytes: inf_server::DEFAULT_SEGMENT_BYTES,
            conn_default_ns: None,
            doc_path_cache_capacity: inf_server::ProgramCacheCapacity::default(),
            segment_recycle_slots: inf_server::DEFAULT_RECYCLE_SLOTS,
            recycle_wait: inf_server::PreallocPolicy::DEFAULT,
            #[cfg(feature = "bench-diagnostics")]
            blind_overwrite_ceiling: false,
            frames_in_flight: inf_server::FramesInFlight::Auto,
            barrier_class: None,
            device_write_mbps: None,
            seal_pace: None,
            fill_window_us: 1_000,
            fill_target_kib: 16,
            // M4.5-S43 (ADR-0092, campaign K 2026-08-26): the FLUSH-class
            // group hold ships at the measured arm's window — 250 µs; `0`
            // is the off arm; inert under the FUA class (rule 3).
            flush_group_window_us: 250,
            device_probe: DeviceProbe::Auto,
            probe_seconds: inf_probe::BOOT_SECONDS_PER_ROW,
            log_staging_mib: 4,
            shutdown_timeout_ms: inf_server::limits::SHUTDOWN_TIMEOUT_MS_DEFAULT,
            shutdown_checkpoint: true,
            accept_handoff: cfg!(target_os = "macos"),
            run_id: [0; 3],
            early_fabric_flush: false,
            remote_first_execute: false,
            fabric_apply_prefetch: true,
            parse_batch_prefetch: true,
            deasync_dispatch: false,
            #[cfg(target_os = "linux")]
            uring: inf_runtime::UringConfig::from_lookup(|_| None),
        }
    }
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let mut maxclients = inf_server::limits::MAXCLIENTS_BOOT_DEFAULT;
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut take = |name: &str| it.next().ok_or_else(|| format!("{name} requires a value"));
        match flag.as_str() {
            "--port" => args.port = take("--port")?.parse().map_err(|e| format!("--port: {e}"))?,
            "--cells" => {
                let cells: u16 = take("--cells")?.parse().map_err(|e| format!("--cells: {e}"))?;
                // ADR-0159 A1.1: `CellCount`'s constructor is the bound's one
                // check, taken here so a count past SLOT_COUNT is refused
                // before the fabric mesh (cells² rings) allocates anything.
                args.cells =
                    inf_foundation::CellCount::new(cells).map_err(|e| format!("--cells {e}"))?;
            }
            "--buffers" => {
                args.buffers = take("--buffers")?.parse().map_err(|e| format!("--buffers: {e}"))?;
            }
            "--maxclients" => {
                maxclients =
                    take("--maxclients")?.parse().map_err(|e| format!("--maxclients: {e}"))?;
            }
            "--buf-size" => {
                args.buf_size =
                    take("--buf-size")?.parse().map_err(|e| format!("--buf-size: {e}"))?;
            }
            "--pin-start" => {
                args.pin_start =
                    Some(take("--pin-start")?.parse().map_err(|e| format!("--pin-start: {e}"))?);
            }
            "--pin-stride" => {
                args.pin_stride =
                    take("--pin-stride")?.parse().map_err(|e| format!("--pin-stride: {e}"))?;
            }
            "--route-local-only" => args.route_local_only = true,
            "--early-fabric-flush" => args.early_fabric_flush = true,
            "--remote-first-execute" => args.remote_first_execute = true,
            "--fabric-apply-prefetch" => args.fabric_apply_prefetch = true,
            "--no-fabric-apply-prefetch" => args.fabric_apply_prefetch = false,
            "--parse-batch-prefetch" => args.parse_batch_prefetch = true,
            "--no-parse-batch-prefetch" => args.parse_batch_prefetch = false,
            "--deasync-dispatch" => args.deasync_dispatch = true,
            "--no-deasync-dispatch" => args.deasync_dispatch = false,
            "--park-us" => {
                let micros: u64 =
                    take("--park-us")?.parse().map_err(|e| format!("--park-us: {e}"))?;
                // ADR-0003 A1.2.7: every park a cell loop issues ends within its ceiling, at
                // most PARK_CEILING_MAX; a longer one is refused here, before any cell starts.
                let ceiling = ParkCeiling::new(std::time::Duration::from_micros(micros));
                args.park = Some(ceiling.map_err(|_| {
                    format!(
                        "--park-us must be <= {} (the longest park a cell loop takes)",
                        PARK_CEILING_MAX.as_micros()
                    )
                })?);
            }
            "--data-dir" => args.data_dir = Some(take("--data-dir")?.into()),
            "--ckpt-interval-bytes" => {
                args.ckpt_interval_bytes = take("--ckpt-interval-bytes")?
                    .parse()
                    .map_err(|e| format!("--ckpt-interval-bytes: {e}"))?;
            }
            "--segment-bytes" => {
                args.segment_bytes = take("--segment-bytes")?
                    .parse()
                    .map_err(|e| format!("--segment-bytes: {e}"))?;
            }
            "--segment-recycle-slots" => {
                args.segment_recycle_slots = take("--segment-recycle-slots")?
                    .parse()
                    .map_err(|e| format!("--segment-recycle-slots: {e}"))?;
                if args.segment_recycle_slots > 8 {
                    return Err(
                        "--segment-recycle-slots is 0..=8 (disk is a product surface)".into()
                    );
                }
            }
            "--no-segment-recycle" => args.segment_recycle_slots = 0,
            #[cfg(feature = "bench-diagnostics")]
            "--blind-overwrite-ceiling" => args.blind_overwrite_ceiling = true,
            "--recycle-wait" => {
                let text = take("--recycle-wait")?;
                args.recycle_wait = inf_server::PreallocPolicy::parse(&text)
                    .ok_or_else(|| format!("--recycle-wait {text}: expected off|quarter|eighth"))?;
            }
            "--conn-default-ns" => {
                let name = take("--conn-default-ns")?;
                if name.is_empty() {
                    return Err("--conn-default-ns needs a namespace name".into());
                }
                args.conn_default_ns = Some(name);
            }
            "--doc-path-cache-size" => {
                let raw = take("--doc-path-cache-size")?
                    .parse::<usize>()
                    .map_err(|error| format!("--doc-path-cache-size: {error}"))?;
                args.doc_path_cache_capacity = inf_server::ProgramCacheCapacity::try_from(raw)
                    .map_err(|error| format!("--doc-path-cache-size: {error}"))?;
            }
            "--frames-in-flight" => {
                let raw = take("--frames-in-flight")?;
                args.frames_in_flight = if raw == "auto" {
                    inf_server::FramesInFlight::Auto
                } else {
                    let k: u8 = raw.parse().map_err(|e| format!("--frames-in-flight: {e}"))?;
                    if !(1..=inf_server::MAX_FRAMES_IN_FLIGHT).contains(&k) {
                        return Err(format!(
                            "--frames-in-flight is auto or 1..={} — bounded, never a queue",
                            inf_server::MAX_FRAMES_IN_FLIGHT
                        ));
                    }
                    inf_server::FramesInFlight::Fixed(k)
                };
            }
            "--sync-pipeline" => {
                // Retired (ADR-0087 D5): the FLUSH-class bound is the
                // ADR-0022 D3 constant; the measured two-in-flight arm is
                // constructed by the harness, never a production flag.
                return Err(
                    "--sync-pipeline was retired by ADR-0087; use --frames-in-flight K".into()
                );
            }
            "--barrier-class" => {
                args.barrier_class = Some(match take("--barrier-class")?.as_str() {
                    "flush" => inf_server::SegmentIoMode::Buffered,
                    "fua" => inf_server::SegmentIoMode::Direct,
                    other => return Err(format!("--barrier-class is flush|fua, got {other}")),
                });
            }
            "--device-write-mbps" => {
                args.device_write_mbps = Some(
                    take("--device-write-mbps")?
                        .parse()
                        .map_err(|e| format!("--device-write-mbps: {e}"))?,
                );
            }
            "--seal-pace" => {
                args.seal_pace = Some(match take("--seal-pace")?.as_str() {
                    "probe" => None,
                    "off" => return Err("--seal-pace off: omit the flag instead".into()),
                    n => Some(n.parse().map_err(|e| format!("--seal-pace: {e}"))?),
                });
            }
            "--fill-window-us" => {
                args.fill_window_us = take("--fill-window-us")?
                    .parse()
                    .map_err(|e| format!("--fill-window-us: {e}"))?;
                // The tick seals a held frame with its barrier (ADR-0013
                // D3 second amendment), so a hold never moves the loss
                // window; 100 ms is still two orders past the design
                // point (1 ms) — the cap stays as a belt.
                if args.fill_window_us > 100_000 {
                    return Err("--fill-window-us is 0..=100000 (µs)".into());
                }
            }
            "--fill-target-kib" => {
                args.fill_target_kib = take("--fill-target-kib")?
                    .parse()
                    .map_err(|e| format!("--fill-target-kib: {e}"))?;
                if !(4..=1024).contains(&args.fill_target_kib) {
                    return Err("--fill-target-kib is 4..=1024 (one block to the FUA bound)".into());
                }
            }
            "--flush-group-window-us" => {
                args.flush_group_window_us = take("--flush-group-window-us")?
                    .parse()
                    .map_err(|e| format!("--flush-group-window-us: {e}"))?;
                // A hold is a fraction of a ≥ 1 ms FLUSH window, never a
                // batch interval of its own (ADR-0092 D2).
                if args.flush_group_window_us > 5_000 {
                    return Err("--flush-group-window-us is 0..=5000 (µs)".into());
                }
            }
            "--device-probe" => {
                args.device_probe = match take("--device-probe")?.as_str() {
                    "auto" => DeviceProbe::Auto,
                    "off" => DeviceProbe::Off,
                    other => return Err(format!("--device-probe is auto|off, got {other}")),
                };
            }
            "--probe-seconds" => {
                args.probe_seconds = take("--probe-seconds")?
                    .parse()
                    .map_err(|e| format!("--probe-seconds: {e}"))?;
                if !inf_probe::SECONDS_PER_ROW_RANGE.contains(&args.probe_seconds) {
                    return Err("--probe-seconds is 1..=60".into());
                }
            }
            "--log-staging-mib" => {
                args.log_staging_mib = take("--log-staging-mib")?
                    .parse()
                    .map_err(|e| format!("--log-staging-mib: {e}"))?;
                // 1 MiB holds any wire-legal command's record; the top is
                // the frame decoder bound (every written frame stays
                // readable by a default-configured reader), so `mib << 20`
                // is exact in a u32.
                let max_mib = inf_server::DEFAULT_MAX_FRAME_LEN >> 20;
                if !(1..=max_mib).contains(&args.log_staging_mib) {
                    return Err(format!(
                        "--log-staging-mib is 1..={max_mib} (the frame decoder bound)"
                    ));
                }
            }
            "--shutdown-timeout-ms" => {
                args.shutdown_timeout_ms = take("--shutdown-timeout-ms")?
                    .parse()
                    .map_err(|e| format!("--shutdown-timeout-ms: {e}"))?;
            }
            "--shutdown-checkpoint" => {
                args.shutdown_checkpoint = match take("--shutdown-checkpoint")?.as_str() {
                    "on" => true,
                    "off" => false,
                    other => return Err(format!("--shutdown-checkpoint is on|off, got {other}")),
                };
            }
            "--accept-handoff" => {
                args.accept_handoff = match take("--accept-handoff")?.as_str() {
                    "on" => true,
                    "off" => false,
                    other => return Err(format!("--accept-handoff is on|off, got {other}")),
                };
            }
            "--version" | "-V" => {
                lines::print(&version_line());
            }
            "--help" | "-h" => {
                lines::print(&format!(
                    "infinityd [--port 6379] [--cells 4] [--maxclients 10000] \
                     [--buffers 4096] [--buf-size 4096] \
                     [--pin-start CORE] [--pin-stride 2] [--route-local-only] [--data-dir PATH] \
                     [--ckpt-interval-bytes N] [--segment-bytes N] [--segment-recycle-slots 1] \
                     [--no-segment-recycle] [--recycle-wait off|quarter|eighth] \
                     [--conn-default-ns NAME] [--doc-path-cache-size N] \
                     [--frames-in-flight auto|K] \
                     [--barrier-class flush|fua] [--device-write-mbps N] [--seal-pace probe|N] \
                     [--fill-window-us 1000] [--fill-target-kib 16] \
                     [--flush-group-window-us 250] [--device-probe auto|off] \
                     [--probe-seconds 1] [--log-staging-mib 4] \
                     [--shutdown-timeout-ms {}] [--shutdown-checkpoint on|off] \
                     [--accept-handoff on|off] [--park-us N] \
                     [--early-fabric-flush] \
                     [--remote-first-execute] \
                     [--fabric-apply-prefetch|--no-fabric-apply-prefetch] \
                     [--parse-batch-prefetch|--no-parse-batch-prefetch] \
                     [--deasync-dispatch|--no-deasync-dispatch] [--version]",
                    inf_server::limits::SHUTDOWN_TIMEOUT_MS_DEFAULT
                ));
            }
            other => return Err(format!("unknown flag {other}")),
        }
    }
    // ADR-0123 A1: the boot capacity, against the cells the flags chose,
    // before any cell or listener exists.
    args.boot_capacity = inf_server::BootCapacity::new(maxclients, args.cells)
        .map_err(|refused| refused.to_string())?;
    // The operator values that reach a cell-crate constructor are bounded
    // here, where a violation is a usage error — never at the constructor's
    // release assert (ADR-0107 D2: `buffer_pool.rs` / `router.rs` C rows
    // cite this function; `--cells` is a `CellCount` from its flag on).
    if args.buffers == 0 {
        return Err("--buffers must be >= 1".into());
    }
    // Batch 12 of the 2026-08-30 review (Theme 4): the io_uring driver
    // addresses provided recv buffers by a u16 buffer id and hands recv
    // lengths to the kernel as i32 — `--buffers 65536` and `--buf-size`
    // above i32::MAX booted, printed "listening", and died in the cell
    // thread's first recv arm (`uring.rs` asserts, proven at the binary).
    // The bound lives here, where every operator value is validated.
    if args.buffers > usize::from(u16::MAX) {
        return Err(format!(
            "--buffers must be <= {} (the io_uring provided-buffer group addresses buffers by u16 \
                 id)",
            u16::MAX
        ));
    }
    if args.buf_size == 0 {
        return Err("--buf-size must be >= 1".into());
    }
    if args.buf_size > i32::MAX as usize {
        return Err(format!(
            "--buf-size must be <= {} (recv lengths are i32 at the io_uring boundary)",
            i32::MAX
        ));
    }
    if args.pin_stride == 0 {
        return Err("--pin-stride must be >= 1".into());
    }
    args.cell_cpu(args.cells.get() - 1)?;
    Ok(args)
}

impl Args {
    /// Startup-only placement; the final cell is validated before allocating the node.
    fn cell_cpu(&self, cell: u16) -> Result<Option<usize>, String> {
        let Some(start) = self.pin_start else { return Ok(None) };
        usize::from(cell)
            .checked_mul(usize::from(self.pin_stride))
            .and_then(|offset| start.checked_add(offset))
            .map(Some)
            .ok_or_else(|| "--pin-start/--pin-stride cell CPU overflow".into())
    }
}

/// The device model a boot runs on (M4.5-S42, ADR-0091 D1/D2): the
/// parsed file, where it came from, and the boot line's sentence.
struct ResolvedIoProperties {
    props: inf_server::IoProperties,
    provenance: inf_server::IoProvenance,
    note: String,
}

/// Load → identity → (probe) → the properties. Boot code, before any
/// cell: blocking I/O and the probe's clocks are fine here.
fn resolve_io_properties(
    dir: &std::path::Path,
    mode: DeviceProbe,
    probe_seconds: u64,
) -> Result<ResolvedIoProperties, String> {
    use inf_server::{IoProperties, IoPropertiesSource, IoProvenance};
    let loaded =
        IoProperties::load(dir).map_err(|e| format!("{e} (fail-stop: fix or remove the file)"))?;
    let Some(props) = loaded else {
        return match mode {
            DeviceProbe::Off => Ok(ResolvedIoProperties {
                props: IoProperties::default(),
                provenance: IoProvenance::default(),
                note: "absent (--device-probe off): the FLUSH class, K = 1, no device budget — \
                       the dev tier; `--device-probe auto` or `inf probe-device` enables the \
                       probed classes (ADR-0091)"
                    .to_owned(),
            }),
            DeviceProbe::Auto => {
                probe_now(dir, probe_seconds, IoPropertiesSource::ProbedAtBoot, "absent")
            }
        };
    };
    let current = inf_probe::identity_of(dir);
    // Identity first, then the block-size assertion on the file that
    // will actually be used (review of 2026-08-26): a foreign model is
    // decided by its identity alone — under `auto` it is re-probed even
    // when its block size would have been refused, exactly as ADR-0091
    // D1 promises; the block-size rule then judges the fresh file.
    match existing_file_decision(&props, &current, mode) {
        FileDecision::Use(verdict) => {
            check_block_size(&props)?;
            let identity_note = identity_note(&props, verdict);
            Ok(ResolvedIoProperties {
                provenance: IoProvenance {
                    source: IoPropertiesSource::File,
                    schema: props.probe_schema,
                    identity: verdict,
                },
                note: format!(
                    "{} (schema {}, {identity_note})",
                    inf_server::IO_PROPERTIES_FILE,
                    props.probe_schema
                ),
                props,
            })
        }
        FileDecision::Refuse(reason) => Err(format!(
            "{}: the model describes another device — {reason}; re-run `inf probe-device {}`, \
             remove the file, or boot with `--device-probe auto` (fail-stop, ADR-0091 D1)",
            inf_server::IO_PROPERTIES_FILE,
            dir.display()
        )),
        FileDecision::Reprobe(reason) => {
            let stale = dir.join("io-properties.toml.stale");
            #[allow(clippy::disallowed_methods, reason = "boot: retain stale device-probe input")]
            std::fs::rename(dir.join(inf_server::IO_PROPERTIES_FILE), &stale)
                .map_err(|e| format!("rename stale io-properties.toml: {e}"))?;
            probe_now(
                dir,
                probe_seconds,
                IoPropertiesSource::Reprobed,
                &format!("stale — {reason}; kept as {}", stale.display()),
            )
        }
    }
}

/// What a boot does with the file it found (ADR-0091 D1, pure — the
/// binary test pins the I/O around it, the unit tests pin the rule).
#[derive(Clone, Debug, PartialEq, Eq)]
enum FileDecision {
    /// Use the file; the identity verdict for `INFO`.
    Use(inf_foundation::IdentityVerdict),
    /// `auto`: rename `.stale` and probe again (the reason, for the log).
    Reprobe(String),
    /// `off`: refuse the boot (the reason, for the operator).
    Refuse(String),
}

/// Identity before block size: a schema-3 file whose identity mismatches
/// the device is stale whatever else it says; schema ≤ 2 files carry no
/// identity and are used as-is (`unverifiable`).
fn existing_file_decision(
    props: &inf_server::IoProperties,
    current: &inf_foundation::DeviceIdentity,
    mode: DeviceProbe,
) -> FileDecision {
    use inf_foundation::IdentityVerdict;
    if props.probe_schema < 3 {
        return FileDecision::Use(IdentityVerdict::Unverifiable);
    }
    match props.identity.mismatch(current) {
        (IdentityVerdict::Mismatch, reason) => {
            let reason = reason.unwrap_or_else(|| "identity mismatch".to_owned());
            match mode {
                DeviceProbe::Off => FileDecision::Refuse(reason),
                DeviceProbe::Auto => FileDecision::Reprobe(reason),
            }
        }
        (verdict, _) => FileDecision::Use(verdict),
    }
}

fn identity_note(
    props: &inf_server::IoProperties,
    verdict: inf_foundation::IdentityVerdict,
) -> String {
    use inf_foundation::IdentityVerdict;
    match verdict {
        IdentityVerdict::Verified => format!(
            "identity verified ({} {} {})",
            props.identity.fs_type,
            props.identity.device_path,
            short_uuid(&props.identity.fs_uuid)
        ),
        IdentityVerdict::Unverifiable => {
            format!("identity unverifiable (schema {})", props.probe_schema)
        }
        IdentityVerdict::Mismatch => "identity mismatch".to_owned(),
    }
}

/// The identity verdict of a file the probe just wrote, re-derived from
/// the device rather than assumed (review of 2026-08-26): a host that
/// exposes neither a filesystem UUID nor a device path writes an empty
/// identity block, and that file is `unverifiable`, not `verified`. A
/// mismatch here is a probe-integrity violation (the file names a device
/// other than the one it was written on) — surfaced typed, fail-stop.
fn probed_identity_verdict(
    props: &inf_server::IoProperties,
    current: &inf_foundation::DeviceIdentity,
) -> Result<inf_foundation::IdentityVerdict, String> {
    use inf_foundation::IdentityVerdict;
    match props.identity.mismatch(current) {
        (IdentityVerdict::Mismatch, reason) => Err(format!(
            "the probe wrote a model whose identity does not match the device it ran on \
             ({}) — fail-stop",
            reason.unwrap_or_default()
        )),
        (verdict, _) => Ok(verdict),
    }
}

/// Run the probe, write the file, read it back the way every later boot
/// will (one parser, one truth).
fn probe_now(
    dir: &std::path::Path,
    probe_seconds: u64,
    source: inf_server::IoPropertiesSource,
    why: &str,
) -> Result<ResolvedIoProperties, String> {
    use inf_server::{IoProperties, IoProvenance};
    say(format!(
        "infinityd: io-properties {why}: probing the device under {} ({probe_seconds} s per row, \
         256 MiB scratch) — once per data directory (ADR-0091 D1)",
        dir.display()
    ));
    let opts = inf_probe::ProbeOptions { seconds_per_row: probe_seconds };
    let (path, report) = inf_probe::run_and_write(dir, opts).map_err(|e| {
        format!(
            "device probe failed under {}: {e} (fix the directory — the probe needs a 256 MiB \
             scratch file — or boot with `--device-probe off`)",
            dir.display()
        )
    })?;
    for line in report.row_lines() {
        say(format!("infinityd: probe: {line}"));
    }
    let props = IoProperties::load(dir)
        .map_err(|e| format!("{e} (the probe wrote a file this binary cannot read)"))?
        .ok_or_else(|| format!("the probe wrote no {}", path.display()))?;
    check_block_size(&props)?;
    let identity = probed_identity_verdict(&props, &inf_probe::identity_of(dir))?;
    Ok(ResolvedIoProperties {
        provenance: IoProvenance { source, schema: props.probe_schema, identity },
        note: format!(
            "{} (schema {}, {:.1} s; identity {} {} {}) → barrier class {}",
            source.as_str(),
            props.probe_schema,
            report.elapsed.as_secs_f64(),
            if props.identity.fs_type.is_empty() { "?" } else { &props.identity.fs_type },
            if props.identity.device_path.is_empty() { "?" } else { &props.identity.device_path },
            short_uuid(&props.identity.fs_uuid),
            report.verdict.class.name()
        ),
        props,
    })
}

/// ADR-0091 D2: a logical block larger than `FRAME_ALIGN` would be a
/// torn-write unit the frame reader's rule does not cover — refuse.
fn check_block_size(props: &inf_server::IoProperties) -> Result<(), String> {
    let logical = props.identity.block_logical_bytes;
    if logical > inf_server::FRAME_ALIGN {
        return Err(format!(
            "io-properties: the device's logical block is {logical} bytes, larger than the \
             {}-byte frame alignment — unsupported (ADR-0086 D3, ADR-0091 D2)",
            inf_server::FRAME_ALIGN
        ));
    }
    Ok(())
}

/// The boot's refusal of a log geometry (ADR-0191 D3): one line
/// naming both flags, the type's sentence and the move that makes the pair
/// legal, then exit 2, the usage-error contract of the boot flags. It runs
/// before any cell, pool or mesh exists and before the node listens.
/// `least` is the least legal segment beside the ring under the class.
fn refuse_log_geometry(refused: inf_server::LogGeometryError, least: u64) -> ! {
    use inf_server::LogGeometryError;
    let fix = match refused {
        LogGeometryError::SegmentBelowFrame { least_segment_bytes, .. } => format!(
            "raise --segment-bytes to at least {least_segment_bytes}, or lower --log-staging-mib"
        ),
        LogGeometryError::SegmentNotAligned { align, .. } => {
            format!("make --segment-bytes a multiple of {align} of at least {least}")
        }
        LogGeometryError::StagingBelowMinimalFrame { .. }
        | LogGeometryError::StagingAboveDecoderBound { .. } => {
            format!(
                "give --log-staging-mib a value in 1..={}",
                inf_server::DEFAULT_MAX_FRAME_LEN >> 20
            )
        }
        LogGeometryError::FramesInFlightOutOfRange { max, .. } => {
            format!("give --frames-in-flight auto or a value in 1..={max}")
        }
    };
    lines::end(
        2,
        format!("infinityd: --segment-bytes/--log-staging-mib: {refused}; {fix}"),
        LINE_LATE,
    );
}

/// Ends a start that the process's open-file limit cannot carry, before a cell
/// exists: past it a directory or a segment is refused halfway through a boot.
fn require_open_files(
    limit: inf_runtime::open_files::OpenFiles,
    cells: inf_foundation::CellCount,
    tiered: usize,
) {
    let need = inf_server::boot_descriptors(cells, tiered);
    if limit.now < need {
        let refused = format!(
            "infinityd: boot refused: {cells} cells with {tiered} tiered namespaces hold {need} \
             files open at once, and the open-file limit is {} at most: raise the hard limit \
             (ulimit -Hn, LimitNOFILE= of a systemd unit) to {need} and one for each client \
             and each file of a tiered table",
            limit.now,
            cells = cells.get(),
        );
        lines::end(1, refused, LINE_LATE);
    }
}

fn short_uuid(uuid: &str) -> String {
    if uuid.is_empty() {
        "(no uuid)".to_owned()
    } else {
        format!("uuid {}…", uuid.chars().take(8).collect::<String>())
    }
}

/// Build provenance (M1-S14): version + commit + target, stamped by
/// `build.rs`. The release pipeline owns `INF_VERSION` via the tag.
fn version_line() -> String {
    format!(
        "infinityd {} (git {}, {})",
        env!("INF_VERSION"),
        env!("INF_GIT_SHA"),
        env!("INF_BUILD_TARGET")
    )
}

fn main() {
    // Before any line: what follows says its lines to `inf-lines`. The refusal
    // is this thread's own to write, as no other is there to.
    if let Err(e) = lines::start() {
        lines::end(1, format!("infinityd: standard error's thread: {e}"), LINE_LATE);
    }
    // The uring driver's selections ride the parse: decoded here, on the main
    // thread, before any cell thread exists (ADR-0209 D2).
    let mut args = match parse_args().map(with_uring_selections) {
        Ok(args) => args,
        Err(e) => {
            lines::end(2, format!("infinityd: {e}"), LINE_LATE);
        }
    };
    // Before the mesh, whose wakeups are the first descriptors a cell has.
    let open_files = match inf_runtime::open_files::raise_open_files() {
        Ok(limit) => limit,
        Err(e) => {
            lines::end(1, format!("infinityd: the open-file limit: {e}"), LINE_LATE);
        }
    };
    require_open_files(open_files, args.cells, 0);
    // The graceful stop (ADR-0124 D1): one flag every cell polls.
    let stop = match inf_runtime::signal::install_stop_flag() {
        Ok(flag) => flag,
        Err(e) => {
            lines::end(1, format!("infinityd: signal handler: {e}"), LINE_LATE);
        }
    };
    // The node identity (ADR-0124 D5): one value for the process life.
    #[allow(
        clippy::disallowed_methods,
        reason = "process main thread: the identity seed, never oracle input"
    )]
    let identity_seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ u64::from(std::process::id()).rotate_left(32);
    args.run_id = splitmix_triple(identity_seed);
    // `fabrics` is only borrowed mutably to install eventfd wakeups, which is
    // Linux-only (see the cfg block below); on other targets the binding is
    // consumed by `into_iter()` and never needs `mut`.
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut fabrics = Mesh::new(args.cells.get(), FABRIC_MESH);

    // Doorbell wakeups (M0-R1, Linux): each cell adopts an eventfd watch;
    // peers wake a parked cell through the park board + LoopWaker. The dev
    // tier (kqueue) falls back to the park-timeout ceiling.
    #[cfg(target_os = "linux")]
    let park_flags: std::sync::Arc<Vec<std::sync::atomic::AtomicBool>> = std::sync::Arc::new(
        (0..args.cells.get()).map(|_| std::sync::atomic::AtomicBool::new(false)).collect(),
    );
    let process_sampler = inf_server::ProcessSampler::default();
    let wiring = std::sync::Arc::new(NodeWiring {
        stop,
        process_board: process_sampler.board(),
        memory_board: std::sync::Arc::new(inf_server::MemoryBoard::new(args.cells.get())),
        quiet_cells: std::sync::atomic::AtomicU16::new(0),
        drained_cells: std::sync::atomic::AtomicU16::new(0),
        stop_reports: (0..args.cells.get()).map(|_| inf_server::StopReport::default()).collect(),
        rings_created: std::sync::Barrier::new(usize::from(args.cells.get())),
        #[cfg(target_os = "linux")]
        park_flags: std::sync::Arc::clone(&park_flags),
    });
    #[cfg(target_os = "linux")]
    let mut wake_fds = Vec::new();
    #[cfg(target_os = "linux")]
    let worker_wake = {
        let mut wakers = Vec::new();
        for _ in 0..args.cells.get() {
            let (fd, waker) = inf_runtime::net::wake_pair().expect("eventfd");
            wake_fds.push(Some(fd));
            wakers.push(waker);
        }
        for fabric in &mut fabrics {
            let wakers = wakers.clone();
            fabric.set_wakeups(std::sync::Arc::clone(&park_flags), move |cell| {
                wakers[usize::from(cell.0)].wake();
            });
        }
        // The control thread's retirement worker ends a parked cell's park
        // after a publish to it the same way (ADR-0156 D3).
        let flags = std::sync::Arc::clone(&park_flags);
        Some(inf_server::CellWake::new(flags, move |cell| {
            wakers[usize::from(cell)].wake();
        }))
    };
    #[cfg(not(target_os = "linux"))]
    let worker_wake: Option<inf_server::CellWake> = None;

    // The data directory, owned before anything else touches it (ADR-0222
    // D1): `LOCK`, and the directory's own lock, free once no write of the
    // last owner's rings can land, which every cell's ring takes over. Both
    // are held until the process ends, by whichever path it does.
    let hold = args.data_dir.as_ref().map(|dir| owner_wait::own_or_exit(dir, stop));

    // The port's owner check (batch 59): a second node of the same uid
    // would *join* a running node's reuseport group and split its
    // connections between two keyspaces, silently. Refuse before any cell
    // binds; port 0 is kernel-assigned and never probed.
    if let Err(e) = inf_runtime::net::probe_port_unowned(args.port) {
        lines::end(1, format!("infinityd: {e}"), LINE_LATE);
    }

    // The key-hash secret (ADR-0232 D2): a data directory's persisted
    // secret — created from OS entropy at its first boot, read on every
    // later one, refused when the directory holds data that predates the
    // ADR — or a fresh secret per memory-only boot. Every store of this
    // node hashes with it. Then the binding scan (D6): every shard's
    // MANIFEST must name this secret, checked before any cell starts.
    let hasher = match &args.data_dir {
        Some(dir) => match inf_server::resolve_key_hash(dir, os_entropy) {
            Ok((hasher, source)) => {
                let binding = match inf_server::verify_key_hash_binding(dir, hasher) {
                    Ok(binding) => binding,
                    Err(e) => {
                        lines::end(1, format!("infinityd: {e}"), LINE_LATE);
                    }
                };
                say(format!(
                    "infinityd: key-hash secret: {} ({}; id {}; {} manifest(s) bound, {} shard(s) \
                     unpublished)",
                    inf_server::KEY_HASH_FILE,
                    match source {
                        inf_server::KeyHashSource::File => "read — siphash13, ADR-0232",
                        inf_server::KeyHashSource::Created =>
                            "created at this first boot — siphash13, ADR-0232",
                    },
                    hasher.identity(),
                    binding.manifests_bound,
                    binding.shards_unpublished
                ));
                hasher
            }
            Err(e) => {
                lines::end(1, format!("infinityd: {e}"), LINE_LATE);
            }
        },
        None => match os_entropy() {
            Ok(bytes) => KeyHasher::from_keys(
                u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes")),
                u64::from_le_bytes(bytes[8..].try_into().expect("8 bytes")),
            ),
            Err(e) => {
                lines::end(
                    1,
                    format!("infinityd: no entropy for the key-hash secret: {e} (fail-stop)"),
                    LINE_LATE,
                );
            }
        },
    };

    // The cell topology binding (ADR-0095, review C8): the slot→cell
    // partition is a fact of the directory, not of this boot's argv —
    // stamped at first boot under the owner lock, derived from the
    // shard set for pre-ADR directories, and a `--cells` that disagrees
    // is a typed refusal before the catalog or any cell is touched
    // (reopening at another count silently loses acked durable data).
    if let Some(dir) = &args.data_dir {
        match inf_server::resolve_topology(dir, args.cells.get()) {
            Ok(source) => say(format!(
                "infinityd: topology: {} cells ({}; {})",
                args.cells.get(),
                match source {
                    inf_server::TopologySource::File => "read — ADR-0095",
                    inf_server::TopologySource::Created => "stamped at this first boot — ADR-0095",
                    inf_server::TopologySource::Adopted =>
                        "derived from the shard set and stamped — ADR-0095 D3",
                },
                inf_server::TOPOLOGY_FILE,
            )),
            Err(e) => {
                lines::end(1, format!("infinityd: {e}"), LINE_LATE);
            }
        }
    }

    // Durable boot order (M2-S08, ADR-0015 D3 — the node_e2e reference):
    // catalog before cells (the id→definition map must exist before any
    // cell replays records naming ids), control thread as the catalog's
    // single writer; each cell then recovers its own log before serving.
    let boot = args.data_dir.clone().map(|dir| {
        // Its names behind their barrier first: a drop an earlier life
        // renamed and did not sync is acted on by no cell (ADR-0243 D2).
        #[allow(
            clippy::disallowed_methods,
            reason = "the boot line's milliseconds, never oracle input"
        )]
        let opening = std::time::Instant::now();
        let catalog = match inf_store::DurableCatalog::open(&StdSegmentFs, &dir) {
            Ok(catalog) => catalog,
            Err(e) => {
                lines::end(
                    1,
                    format!("infinityd: catalog load failed (fail-stop): {e}"),
                    LINE_LATE,
                );
            }
        };
        #[allow(
            clippy::disallowed_methods,
            reason = "the boot line's milliseconds, never oracle input"
        )]
        let took = opening.elapsed();
        say(format!(
            "infinityd: catalog: {}; read and its directory synced in {} ms",
            if catalog.found().is_some() { "META" } else { "none yet" },
            took.as_millis()
        ));
        let tiered = catalog.found().map_or(0, |found| {
            found.entries.iter().filter(|namespace| namespace.tier.is_some()).count()
        });
        require_open_files(open_files, args.cells, tiered);
        #[allow(
            clippy::disallowed_methods,
            reason = "process main thread: the wall-clock boot stamp, never oracle input"
        )]
        let boot_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        // A catalog over the node's tiered namespace lifetimes is refused
        // here, before any cell (ADR-0148 D5): nothing of it is served.
        let (control, ckpt_issuers, parts) = match inf_server::spawn_control(
            StdSegmentFs,
            dir.clone(),
            &catalog,
            args.cells,
            boot_unix_ms,
            worker_wake,
        ) {
            Ok(started) => started,
            Err(refused) => {
                lines::end(1, format!("infinityd: boot refused: {refused}"), LINE_LATE);
            }
        };
        control.set_machine_memory(inf_runtime::net::machine_memory_bytes().unwrap_or(0));
        // Device-model lifecycle (M4.5-S42, ADR-0091 D1): the file, the
        // device's identity, and — under `auto` — the probe, before any
        // cell starts. A malformed or foreign file is a refusal, never a
        // silent fallback to the slow class.
        let resolved = match resolve_io_properties(&dir, args.device_probe, args.probe_seconds) {
            Ok(resolved) => resolved,
            Err(e) => {
                lines::end(1, format!("infinityd: {e}"), LINE_LATE);
            }
        };
        say(format!("infinityd: io-properties: {}", resolved.note));
        let (mut io, provenance) = (resolved.props, resolved.provenance);
        // Barrier class (M4.5-S34, ADR-0086 D7): the probe file decides,
        // the flag overrides.
        let source = match args.barrier_class {
            Some(forced) => {
                io.io_mode = forced;
                "--barrier-class"
            }
            None => provenance.source.as_str(),
        };
        let class = match io.io_mode {
            inf_server::SegmentIoMode::Direct => "fua",
            inf_server::SegmentIoMode::Buffered => "flush",
        };
        // K (ADR-0087 D5 as amended 2026-08-22): resolved from the class
        // just decided, before the staging ring is sized — the resolver
        // takes the class, the config takes the resolver's answer.
        let frames_in_flight = args.frames_in_flight.resolve(io.io_mode);
        say(format!(
            "infinityd: log barrier class {class} (source: {source}; fua_max_frame_bytes {}; \
             probed p50 fua {} µs / flush {} µs); frames in flight {} ({}) × {} MiB staging",
            io.fua_max_frame_bytes,
            io.fua_p50_us_4k,
            io.flush_p50_us_4k,
            frames_in_flight,
            args.frames_in_flight.source(io.io_mode),
            args.log_staging_mib
        ));
        if io.io_mode == inf_server::SegmentIoMode::Direct {
            say(format!(
                "infinityd: segment recycling {} (ADR-0090)",
                match args.segment_recycle_slots {
                    0 => "off".to_owned(),
                    n => format!(
                        "on, {n} slot(s) × {} MiB per cell, pool wait {}",
                        args.segment_bytes >> 20,
                        args.recycle_wait
                    ),
                }
            ));
        }
        // Device model (M4.5-S36, ADR-0088 D6): the probe file's schema-2
        // rows, the flag overriding the write rate, absence named loudly
        // — an unbudgeted cell is today's behaviour, never a silent one.
        if let Some(mbps) = args.device_write_mbps {
            io.device.write_bytes_per_s = mbps << 20;
        }
        if io.device.is_absent() {
            say(format!(
                "infinityd: device model absent (io-properties schema {}): background I/O is \
                 unbudgeted and frame sealing unpaced — run `inf probe-device` to enable the \
                 device budget (ADR-0088)",
                io.probe_schema
            ));
        } else {
            let share = io.device.share(args.cells.get());
            say(format!(
                "infinityd: device model probed (schema {}): write {} MiB/s, {} ops/s (qd4 \
                 barriers {}/s); per-cell share write {} MiB/s",
                io.probe_schema,
                io.device.write_bytes_per_s >> 20,
                io.device.write_ops_per_s,
                io.write_ops_per_s_4k_qd4,
                share.write_bytes_per_s >> 20,
            ));
        }
        say(format!(
            "infinityd: checkpoint cap replay term {} MiB/s per cell ({}; ADR-0088 D4 as amended)",
            replay_bytes_per_s_per_cell(
                io.device.read_bytes_per_s,
                io.read_bytes_per_s_256k_qd1,
                args.cells.get()
            ) >> 20,
            replay_term_origin(
                io.device.read_bytes_per_s,
                io.read_bytes_per_s_256k_qd1,
                args.cells.get()
            )
        ));
        // The seal pacer (ADR-0088 D2b) is an explicit arm: off unless asked.
        let seal_barriers_per_s = match args.seal_pace {
            None => 0,
            Some(None) => {
                if io.write_ops_per_s_4k_qd4 == 0 {
                    lines::end(
                        1,
                        "infinityd: --seal-pace probe needs a schema-2 io-properties.toml with \
                         write_ops_per_s_4k_qd4 (run `inf probe-device`)"
                            .to_owned(),
                        LINE_LATE,
                    );
                }
                io.write_ops_per_s_4k_qd4
            }
            Some(Some(n)) => n,
        };
        if seal_barriers_per_s > 0 {
            say(format!(
                "infinityd: seal pace {} barriers/s per device → {} per cell (ADR-0088 D2b arm)",
                seal_barriers_per_s,
                seal_barriers_per_s / u64::from(args.cells.get())
            ));
        }
        // ADR-0191 D3: the log's geometry is judged here, where the class
        // is known, before any cell, pool or mesh exists and before the
        // node listens. Every cell's ring and rotor are built from it.
        let staging = inf_server::StagingConfig {
            capacity_bytes: args.log_staging_mib << 20,
            frames_in_flight,
        };
        let segment = inf_server::SegmentConfig {
            segment_bytes: args.segment_bytes,
            io_mode: io.io_mode,
            fua_max_frame_bytes: io.fua_max_frame_bytes,
            recycle_slots: args.segment_recycle_slots,
            prealloc: args.recycle_wait,
            ..Default::default()
        };
        let geometry = match inf_server::LogGeometry::new(staging, segment) {
            Ok(geometry) => geometry,
            Err(refused) => {
                refuse_log_geometry(refused, inf_server::least_segment_bytes(staging, segment))
            }
        };
        let boot = (dir, catalog, control, io, seal_barriers_per_s, geometry, provenance);
        (boot, ckpt_issuers, parts, tiered)
    });
    // Each cell takes its own checkpoint allowance (ADR-0159 A1.2). The
    // control writer's quota paid the boot restamp; this binary makes no
    // direct requests, so the host drops it. Each cell's tier-file
    // transport part stays with the spawns until its thread exists; no exit
    // from here drops one (`lines::end` runs no destructor).
    let (boot, mut cell_issuers, mut cell_parts, tiered) = match boot {
        Some((boot, issuers, parts, tiered)) => {
            (Some(boot), issuers.cells.into_iter(), parts.into_iter(), tiered)
        }
        None => (None, Vec::new().into_iter(), Vec::new().into_iter(), 0),
    };

    say(version_line());
    say(format!(
        "infinityd: {} cells, port {}, backend {}, route {}, accept-handoff {}",
        args.cells.get(),
        args.port,
        backend_name(),
        if args.route_local_only { "local-only" } else { "natural" },
        if args.accept_handoff { "on" } else { "off" }
    ));
    say(format!(
        "infinityd: open files: limit {}, started with {}; this start holds {}, and each client \
         and each file of a tiered table one more",
        open_files.now,
        open_files.found,
        inf_server::boot_descriptors(args.cells, tiered)
    ));
    let mut cache_boot = inf_server::CacheBootGroup::new(args.cells.non_zero());
    let reports = std::sync::Arc::clone(&wiring);
    let watched = supervise::Stop {
        asked: stop,
        timeout_ms: args.shutdown_timeout_ms,
        last_report: move |cell: CellId| reports.stop_reports[usize::from(cell.0)].last(),
    };
    // One cell a `next`. The iterator drops once every cell is spawned, so an
    // unissued boot permit fails the group before `supervise` waits on a cell.
    let cells = fabrics.into_iter().enumerate().map(move |(i, fabric)| {
        let Some(cache_permit) = cache_boot.next() else {
            lines::end(
                1,
                "infinityd: fabric exceeds the validated boot topology".to_owned(),
                LINE_LATE,
            );
        };
        let args = args.clone();
        let boot = boot.clone();
        let ckpt_issuer = cell_issuers.next();
        let hold = hold.cloned();
        let wiring = std::sync::Arc::clone(&wiring);
        #[cfg(target_os = "linux")]
        let wake_fd = wake_fds[i].take();
        #[cfg(not(target_os = "linux"))]
        let wake_fd = None;
        let cell = i as u16;
        // The part crosses on a one-slot channel, sent only once the thread
        // exists: the closure holds the receiver, never a part, so a refused
        // spawn drops none.
        let (part_tx, part_rx) = std::sync::mpsc::sync_channel(1);
        let part = cell_parts.next();
        let spawned = std::thread::Builder::new().name(format!("cell-{i}")).spawn(move || {
            // Fail-stop at the thread boundary (M2.5-S01 mechanism 2): a cell
            // that cannot run takes the node down loudly, here and now.
            // `cell_main` ends every failure in `exit_failed` and returns only
            // from a drained stop, so to `supervise` a thread that ended is a
            // cell that stopped clean. The whole body is under `catch_unwind`,
            // its captures moved in, so no panic of it is read as one: one
            // before the cell's loop existed ends here, a later one ended the
            // process in `cell_main`.
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                // A refused receive (the assembly gone) is the cell's failure.
                let part = match part_rx.recv() {
                    Ok(part) => part,
                    Err(error) => exit_failed(cell, &error),
                };
                let launch =
                    CellLaunch { cell, fabric, wake_fd, cache_permit, ckpt_issuer, part, hold };
                cell_main(launch, &args, boot, hasher, &wiring)
            }));
            match ended {
                Ok(clean) => clean,
                Err(_) => exit_panicked(CellId(cell)),
            }
        });
        let handle = match spawned {
            Ok(handle) => handle,
            Err(error) => exit_failed(cell, &error),
        };
        // The closure holds the receiver until it receives: never refused.
        if part_tx.send(part).is_err() {
            exit_failed(cell, &"its thread ended before its tier part arrived");
        }
        handle
    });
    supervise::supervise(process_sampler, watched, cells)
}

/// What every cell shares with the node: the park board (doorbell
/// wakeups, M0-R1) and the graceful stop (ADR-0231 D3) — the signal flag,
/// the count of cells that reached `Drained`, and each cell's own report.
struct NodeWiring {
    stop: &'static std::sync::atomic::AtomicBool,
    process_board: std::sync::Arc<inf_server::ProcessBoard>,
    /// Every cell's memory gauges, which `INFO` folds for the node.
    memory_board: std::sync::Arc<inf_server::MemoryBoard>,
    quiet_cells: std::sync::atomic::AtomicU16,
    drained_cells: std::sync::atomic::AtomicU16,
    /// Where each cell stands in the stop, by cell id: that cell alone writes
    /// its own and reads it back, the supervisor reads them all.
    stop_reports: Box<[inf_server::StopReport]>,
    /// Every cell's driver exists (`cell_main`): the ring's mandatory
    /// RLIMIT_MEMLOCK charge precedes any cell's optional registration.
    rings_created: std::sync::Barrier,
    #[cfg(target_os = "linux")]
    park_flags: std::sync::Arc<Vec<std::sync::atomic::AtomicBool>>,
}

/// Three SplitMix64 outputs — the 40-hex identity's digits.
fn splitmix_triple(seed: u64) -> [u64; 3] {
    let mut state = seed;
    let mut out = [0u64; 3];
    for word in &mut out {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        *word = z ^ (z >> 31);
    }
    out
}

type Boot = Option<(
    std::path::PathBuf,
    inf_store::DurableCatalog,
    std::sync::Arc<inf_server::ControlHandle>,
    inf_server::IoProperties,
    // The seal pacer's device rate (ADR-0088 D2b arm; 0 = off).
    u64,
    // The log's checked geometry: the staging ring of K buffers, K resolved
    // from the barrier class at boot (ADR-0087 D5 as amended), beside the
    // segment (ADR-0191 D3).
    inf_server::LogGeometry,
    inf_server::IoProvenance,
)>;

/// Cache refusal crosses the same boot Result before a listener can be created.
/// The node holds the cell's boot arrival until its plane is built (ADR-0149 D1).
/// `hasher` is the cell's, the one its keyspace takes (ADR-0239 D2.2).
fn boot_node_info(
    config: inf_server::ConfigStore,
    hasher: KeyHasher,
    permit: inf_server::CacheBootPermit,
) -> std::io::Result<(Rc<NodeInfo>, inf_server::ClientAdmission)> {
    let (node, admission) = NodeInfo::try_new(config, hasher)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::OutOfMemory, error))?;
    Ok((node.into_boot_group(permit), admission))
}

/// The resources transferred once to their owning cell at thread launch.
struct CellLaunch {
    cell: u16,
    fabric: CellFabric,
    wake_fd: Option<std::os::fd::OwnedFd>,
    cache_permit: inf_server::CacheBootPermit,
    /// This cell's checkpoint allowance on a durable boot (ADR-0159 A1.2).
    ckpt_issuer: Option<inf_server::CellIssuer>,
    /// This cell's tier-file transport part on a durable boot (ADR-0156 D2).
    part: Option<inf_server::CellPart<inf_server::StdSegmentFile>>,
    /// The data directory's hold on a durable boot: this cell's ring keeps it
    /// (ADR-0222 D3).
    hold: Option<inf_runtime::OwnerHold>,
}

/// A cell's drained stop: made only at `Drained`, where its transport is
/// Retired, so `cell_main` returns only from there; every failure ends in
/// [`exit_failed`] instead, and no `?` compiles in it. Each cell's thread
/// returns one, so a thread that ended is the clean end `supervise` reads.
struct CleanStop(());

/// A cell's failure after the boot reservation: the cell's error line,
/// then exit 1, which runs no destructor, so no part or backing the cell
/// holds drops before its retirement (ADR-0157 D3).
fn exit_failed(cell: u16, error: &dyn std::fmt::Display) -> ! {
    lines::end(1, format!("infinityd: cell {cell} failed: {error}"), LINE_LATE);
}

/// Ends the process for a cell that panicked: the hook has said the panic.
/// Nothing here panics: a second panic would abort, with another status.
fn exit_panicked(cell: CellId) -> ! {
    lines::end(101, format!("infinityd: cell {} panicked — fail-stop", cell.0), LINE_LATE);
}

/// A fallible step of `cell_main`: its value, else [`exit_failed`] with its
/// error.
macro_rules! or_exit {
    ($cell:expr, $step:expr) => {
        match $step {
            Ok(value) => value,
            // Canary `inf_canary_cell_exit_drops_plane`: the error returns
            // from the cell instead, dropping its plane and its part.
            Err(_) if cfg!(inf_canary_cell_exit_drops_plane) => return CleanStop(()),
            Err(error) => exit_failed($cell, &error),
        }
    };
}

fn cell_main(
    launch: CellLaunch,
    args: &Args,
    boot: Boot,
    hasher: KeyHasher,
    wiring: &NodeWiring,
) -> CleanStop {
    let CellLaunch { cell, fabric, wake_fd, cache_permit, ckpt_issuer, part, hold } = launch;
    // Setup-phase narration (M2.5-S01): the 500-cycle storm caught cells
    // stalling BEFORE the first loop iteration ("spawned" forever) — every
    // setup step below publishes its phase so a kernel-side stall names
    // itself on the RecoveryBoard instead of wedging silently.
    let mark = |code: u8| {
        if let Some((_, _, control, _, _, _, _)) = &boot {
            control.recovery_board().slot(cell).publish_phase(code);
        }
    };
    if let Some(cpu) = or_exit!(cell, args.cell_cpu(cell)) {
        or_exit!(cell, pin_current_thread(cpu));
    }
    let config = inf_server::ConfigStore::with_path_cache_capacity(args.doc_path_cache_capacity)
        .with_boot_capacity(args.boot_capacity);
    let (node, admission) = or_exit!(cell, boot_node_info(config, hasher, cache_permit));
    mark(11); // setup:pool
    let mut pool = BufferPool::new(args.buffers, args.buf_size);
    mark(12); // setup:driver
    let mut driver = or_exit!(
        cell,
        make_driver(args, hold)
            .map_err(|e| std::io::Error::new(e.kind(), format!("driver setup (ring create): {e}")))
    );
    // io_uring charges registered buffers to the user's one RLIMIT_MEMLOCK
    // budget and, on the kernels this is for, a ring too: from 6.14 until 7.3
    // or its backport (6.18.68 has it). The registration probe degrades on
    // refusal, but a refused probe first charges up to the limit, and a sibling creating
    // its ring inside that window fails with ENOMEM and stops the node. So
    // the mandatory charge goes first: every ring exists before any cell
    // registers. A cell that fails before the barrier exits the process.
    mark(17); // setup:ring-barrier
    wiring.rings_created.wait();
    mark(13); // setup:register
    or_exit!(cell, driver.register_pool(&mut pool));
    #[cfg(target_os = "linux")]
    if let Some(fd) = wake_fd {
        driver.adopt_wake_fd(fd);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = wake_fd;
    if cell == 0 {
        say(format!("infinityd: capabilities {:?}", driver.capabilities()));
        #[cfg(target_os = "linux")]
        say(format!("infinityd: uring selections {}", args.uring));
    }
    // The listener publishes the cell, so it binds after the ring and pool
    // are reserved: a boot that fails above refuses a connection instead of
    // accepting it into a backlog the exiting process then resets.
    mark(10); // setup:listen
    let listener = or_exit!(cell, listen_reuseport(args.port));
    if cell == 0 {
        say(format!("infinityd: listening on {}", or_exit!(cell, bound_port(&listener))));
    }

    node.process_board.replace(Some(std::sync::Arc::clone(&wiring.process_board)));
    // Canary `inf_canary_memory_board_durable_only`: a node with no data
    // directory has no board, so its `INFO` answers for one cell.
    if boot.is_some() || !cfg!(inf_canary_memory_board_durable_only) {
        node.memory_board.replace(Some(std::sync::Arc::clone(&wiring.memory_board)));
    }
    // The cell's one clock, which the loop and the recovery take below, and
    // its anchor: everything downstream converts through it (L7: the simulator
    // injects its own clock and sets no anchor, so a simulated node keeps
    // zeros).
    let clock = CellClock::start();
    let wall_anchor = clock.wall_anchor();
    node.wall_anchor.set(wall_anchor);
    node.rng_state.set(wall_anchor.1 ^ (u64::from(cell) << 48) ^ 0x9E37_79B9_7F4A_7C15);
    node.run_id.set(args.run_id);
    node.tcp_port.set(args.port);
    node.process_id.set(std::process::id());
    if let Some(name) = &args.conn_default_ns {
        *node.conn_default_ns.borrow_mut() = Some(name.clone().into_bytes());
    }
    // Durable boot (M2-S08/S11/S15): the catalog seeds the keyspace, then
    // the cell serves from its first iteration — answering `-LOADING` —
    // while MAINTAIN replays MANIFEST → checkpoint → tail in bounded
    // steps (the recovery I/O itself stays the sanctioned §3.3 boot-time
    // blocking exception, now sliced). Progress/summary lines come from
    // the control thread's recovery board.
    mark(14); // setup:keyspace
    // The node's keyspace is cataloged (ADR-0189 D4): seeded from `META`'s
    // decode, or the empty catalog of a fresh data directory, so a
    // namespace entry changes only with the catalog writer's receipt. A
    // node with no data directory has no catalog writer and answers no DDL.
    // The plane builds it from this seed on its cell's census.
    let store_cfg = StoreConfig { hasher, ..StoreConfig::default() };
    let seed = match &boot {
        Some((_, catalog, ..)) => {
            KeyspaceSeed::Cataloged { cfg: store_cfg, catalog: catalog.clone() }
        }
        None => KeyspaceSeed::Uncataloged { cfg: store_cfg, specs: Vec::new() },
    };
    let mut durable = None;
    if let Some((dir, _catalog, control, io, seal_barriers_per_s, geometry, provenance)) = &boot {
        let cfg = inf_server::DurableConfig {
            data_dir: dir.clone(),
            geometry: *geometry,
            // ADR-0088 D4 as amended twice (M4.5-S34 campaign M3; the
            // second amendment): the cap's replay term is `min(qd1, qd4 ÷
            // cells)` when the model carries both read rows, `qd4 ÷
            // max(cells, 4)` on a schema-3 file, else the D4 constant —
            // conservative at every cell count.
            ckpt: inf_server::CkptConfig {
                interval_bytes: args.ckpt_interval_bytes,
                replay_bytes_per_s: replay_bytes_per_s_per_cell(
                    io.device.read_bytes_per_s,
                    io.read_bytes_per_s_256k_qd1,
                    args.cells.get(),
                ),
                ..Default::default()
            },
            // Boot-read prefetch (M2.5-S08; ADR-0109): recovery reads hint
            // the next window so cold replay's device read overlaps apply.
            // Only when this cell recovers alone — N parallel recovering
            // cells already saturate the device, and N extra prefetch
            // streams cost sequential locality (the S08 A/B's measured
            // regime split). Boot-scoped by type: the wrapper lives inside
            // `Recovery`; the plane's filesystem stays `StdSegmentFs`.
            recover: inf_server::RecoverConfig {
                boot_prefetch: args.cells.get() == 1,
                ..inf_server::RecoverConfig::default()
            },
            flush_bound: 1,
            fua_p50_us_probed: io.fua_p50_us_4k,
            // ADR-0178 D2, ADR-0088 D2b: static per-cell shares, computed once here
            // (L1). Absent ⇒ `Default` ⇒ unbudgeted and unpaced.
            device: inf_server::DeviceConfig {
                model_share: io.device.share(args.cells.get()),
                seal_barriers_per_s: seal_barriers_per_s / u64::from(args.cells.get()),
                provenance: *provenance,
            },
            // M4.5-S39a (ADR-0089, third amendment): the fill policy at
            // the design point by default; `--fill-window-us 0` is the
            // pre-S39a cadence (the baseline arm).
            fill: inf_server::FillConfig {
                window: inf_foundation::time::Nanos::from_micros(args.fill_window_us),
                target_bytes: args.fill_target_kib << 10,
            },
            // M4.5-S43 (ADR-0092, campaign K): the FLUSH-class group hold —
            // 250 µs by default since 2026-08-26, `0` the off arm.
            group: inf_server::GroupHoldConfig {
                window: inf_foundation::time::Nanos::from_micros(args.flush_group_window_us),
            },
            ack_wakes_per_turn: inf_server::limits::ACK_WAKES_PER_TURN,
        };
        // The issuer's checks need no plane, so they refuse before the cell's
        // boot arrival completes (ADR-0149 D1); `set_control` re-runs the
        // wiring check on the built plane's same cell and cell count.
        let issuer = or_exit!(
            cell,
            ckpt_issuer.ok_or("a durable boot minted no checkpoint issuer for this cell")
        );
        let issuer = or_exit!(cell, issuer.check_wiring(control, CellId(cell), args.cells.get()));
        durable = Some((cfg, std::sync::Arc::clone(control), issuer));
    }
    // Multi-cell dev-tier (kqueue, no wakeups) still parks briefly so a
    // parked peer notices doorbells within the ceiling.
    // These defaults are this binary's settings, not bounds: the bound is PARK_CEILING_MAX,
    // which the flag's check and the ceiling's one constructor hold. Checked before the
    // plane's build, so a refusal precedes the cell's boot arrival (ADR-0149 D1).
    let park_us = if args.cells.get() > 1 { 500 } else { 5_000 };
    let park = match args.park {
        Some(ceiling) => ceiling,
        None => or_exit!(cell, ParkCeiling::new(std::time::Duration::from_micros(park_us))),
    };
    mark(15); // setup:plane
    // A refused build (its seed, executor, timers or plane start) ends the
    // cell's setup before its loop exists and before its boot arrival
    // completes, so no peer arms its listener (ADR-0149 D1); the cell's
    // thread ends the process with its text.
    let built = ServerPlane::new(
        CellId(cell),
        args.cells.get(),
        listener.into_raw_fd(), // the driver owns the listener fd now
        seed,
        fabric,
        Rc::clone(&node),
        admission,
        NoopObserver,
        args.route_local_only,
    );
    let (mut plane, serve_mark, timer_set, executor) = or_exit!(cell, built);
    // The part into the plane by an infallible store, before any fallible
    // step: from here it lives in the plane, which no exit drops.
    if let Some(part) = part {
        plane.hold_tier_part(part);
    }
    let mut recovers = None;
    if let Some((cfg, control, issuer)) = durable {
        or_exit!(cell, plane.set_control(control, issuer));
        recovers = Some(cfg);
    }
    // Doorbell wakeups (Linux): peers end this cell's park via eventfd, so
    // the park timeout is a fallback, not the hop-latency ceiling. The park
    // board only helps when the driver has a wake watch.
    // Accepted fds are TCP sockets: `tcp-keepalive` applies (ADR-0123 D3).
    plane.set_tcp_transport(true);
    plane.set_stop_checkpoint(args.shutdown_checkpoint);
    plane.set_accept_handoff(args.accept_handoff);
    plane.set_early_fabric_flush(args.early_fabric_flush);
    plane.set_fabric_apply_prefetch(args.fabric_apply_prefetch);
    plane.set_parse_batch_prefetch(args.parse_batch_prefetch);
    plane.set_deasync_dispatch(args.deasync_dispatch);
    #[cfg(feature = "bench-diagnostics")]
    if args.blind_overwrite_ceiling {
        say(format!(
            "infinityd: BLIND-OVERWRITE CEILING ARM (bench-diagnostics) — unsound, never serve"
        ));
        plane.set_blind_overwrite_ceiling(true);
    }
    #[cfg(target_os = "linux")]
    plane.set_park_flags(std::sync::Arc::clone(&wiring.park_flags));
    let config = LoopConfig {
        park_default: park,
        remote_first_execute: args.remote_first_execute,
        ..Default::default()
    };
    let mut cell_loop =
        CellLoop::new(driver, clock.clone(), pool, config, serve_mark, timer_set, executor);
    // The last of this frame's owners: the kernel may be over the memory of
    // any of those above it.
    let _ends = EndsOnPanic::of(CellId(cell), exit_panicked);
    if let Some(cfg) = recovers {
        // Recovery takes this loop's own ring, which holds the directory
        // since before its first request (ADR-0222 D3).
        let pinned = or_exit!(
            cell,
            cell_loop.pinned().ok_or("a durable boot's driver does not hold the data directory")
        );
        // The bare filesystem is the plane's for the node's life; the
        // boot-read prefetch rides `cfg.recover.boot_prefetch` inside
        // `Recovery` and never escapes it (ADR-0109).
        plane.begin_recovery(StdSegmentFs, &cfg, cell, clock.now(), pinned);
    }

    mark(16); // setup:loop — the next publish is drive_recovery's phase 1
    let mut iterations: u64 = 0;
    // The graceful stop (ADR-0231 D3): `deadline` is set at the request, for
    // a cell that runs; `supervise` holds the node's bound for one that does not.
    // Two node-wide barriers: every cell `Quiet` (no connection anywhere,
    // so no client-driven hop is in flight) before any cell's stop
    // checkpoint, and every cell `Drained` before any thread returns.
    let mut deadline: Option<std::time::Instant> = None;
    let mut counted_quiet = false;
    let mut counted = false;
    let report = &wiring.stop_reports[usize::from(cell)];
    loop {
        or_exit!(cell, cell_loop.run_iteration(&mut plane));
        node.loop_snapshot
            .capture_if_requested(cell_loop.iteration_histogram(), cell_loop.counters());
        if let Some(err) = plane.take_boot_error() {
            // §8.4 fail-stop: recovery refused — the whole node stops,
            // immediately (a half-recovered node must never serve).
            lines::end(
                1,
                format!("infinityd: cell {cell} boot failed (fail-stop): {err}"),
                LINE_LATE,
            );
        }
        if deadline.is_none() && wiring.stop.load(std::sync::atomic::Ordering::Acquire) {
            report.store(plane.stop_phase());
            if cell == 0 {
                say(format!("infinityd: stop requested — draining {} cells", args.cells.get()));
            }
            plane.request_stop();
            #[allow(
                clippy::disallowed_methods,
                reason = "the operator's wall-clock stop bound, never oracle input"
            )]
            let now = std::time::Instant::now();
            deadline = Some(now + std::time::Duration::from_millis(args.shutdown_timeout_ms));
        }
        if let Some(due) = deadline {
            let phase = plane.stop_phase();
            if report.last() != Some(phase) {
                report.store(phase);
            }
            if !counted_quiet
                && matches!(phase, inf_server::StopPhase::Quiet | inf_server::StopPhase::Drained)
            {
                counted_quiet = true;
                wiring.quiet_cells.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
            if wiring.quiet_cells.load(std::sync::atomic::Ordering::Acquire) == args.cells.get() {
                plane.finish_stop();
            }
            if !counted && phase == inf_server::StopPhase::Drained {
                counted = true;
                wiring.drained_cells.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
            if wiring.drained_cells.load(std::sync::atomic::Ordering::Acquire) == args.cells.get() {
                // The next boot's first try finds the directory free, unless a
                // file write or sync is still in this ring (ADR-0222 D4).
                cell_loop.release(plane);
                return CleanStop(());
            }
            // Only a cell still draining takes the deadline, so the line
            // names a cell that holds the stop and the wait that holds it
            // (ADR-0199 D3); a drained cell keeps iterating for its peers.
            #[allow(
                clippy::disallowed_methods,
                reason = "the operator's wall-clock stop bound, never oracle input"
            )]
            let now = std::time::Instant::now();
            if phase != inf_server::StopPhase::Drained && now > due {
                let hold = plane
                    .stop_hold()
                    .map_or_else(|| "no wait named yet".to_owned(), |hold| format!("{hold:?}"));
                let timed_out: Result<(), String> = Err(format!(
                    "stop drain timed out after {} ms in phase {:?}, held by {hold} ({} of {} \
                     cells drained)",
                    args.shutdown_timeout_ms,
                    plane.stop_phase(),
                    wiring.drained_cells.load(std::sync::atomic::Ordering::Acquire),
                    args.cells.get()
                ));
                or_exit!(cell, timed_out);
            }
        }
        iterations += 1;
        if iterations.is_multiple_of(STATS_EVERY) {
            let tw = cell_loop.tripwires();
            node.tripwires.set([tw[0].1, tw[1].1, tw[2].1, tw[3].1, tw[4].1]);
            node.raw_counters.set(cell_loop.counters());
        }
    }
}

/// `args` with the uring driver's selections decoded from the process
/// environment: the three variables `UringConfig::from_lookup` names, each
/// selecting when present, read once at boot (ADR-0209 D2). No cell reads
/// the environment. Off Linux there is no uring driver and `args` passes
/// through.
#[cfg(target_os = "linux")]
fn with_uring_selections(mut args: Args) -> Args {
    #[allow(clippy::disallowed_methods, reason = "boot: decoded before any cell thread exists")]
    let uring = inf_runtime::UringConfig::from_lookup(std::env::var_os);
    args.uring = uring;
    args
}

#[cfg(not(target_os = "linux"))]
fn with_uring_selections(args: Args) -> Args {
    args
}

/// A cell's ring (ADR-0179 A1.1): 512 submissions, 1,024 completions.
#[cfg(target_os = "linux")]
const RING: inf_runtime::RingEntries = inf_runtime::RingEntries::of::<512>();

/// A cell's driver over that ring. A refusal names the shape asked for, so its line says what the
/// kernel had no room for.
#[cfg(target_os = "linux")]
fn make_driver(
    args: &Args,
    hold: Option<inf_runtime::OwnerHold>,
) -> std::io::Result<inf_runtime::UringDriver> {
    let made = match hold {
        Some(hold) => inf_runtime::UringDriver::pinned(RING, args.uring, hold),
        None => inf_runtime::UringDriver::new(RING, args.uring),
    };
    made.map_err(|e| std::io::Error::new(e.kind(), format!("{e} ({RING})")))
}

#[cfg(target_os = "macos")]
fn make_driver(
    _args: &Args,
    hold: Option<inf_runtime::OwnerHold>,
) -> std::io::Result<inf_runtime::KqueueDriver> {
    match hold {
        Some(hold) => inf_runtime::KqueueDriver::pinned(hold),
        None => inf_runtime::KqueueDriver::new(),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn make_driver(
    _args: &Args,
    _hold: Option<inf_runtime::OwnerHold>,
) -> std::io::Result<never::NoBackend> {
    Err(std::io::Error::other("no backend: build with --features uring on Linux"))
}

/// Uninhabitable backend for targets without one — keeps the generic node
/// code compiling everywhere while `make_driver` always errors first.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod never {
    use inf_alloc::BufferPool;
    use inf_runtime::{BackendDriver, Capabilities, Completion, IoOp, SubmitStats, Wait};

    pub struct NoBackend(core::convert::Infallible);

    impl inf_runtime::HoldsRing for NoBackend {
        fn pin(&self, _: &inf_runtime::LoopSeal) -> Option<&inf_runtime::Pinned> {
            match self.0 {}
        }

        fn release_hold(&mut self, _: &inf_runtime::LoopSeal) -> inf_runtime::CellMemory {
            match self.0 {}
        }
    }

    impl BackendDriver for NoBackend {
        fn push(&mut self, _: IoOp) {
            match self.0 {}
        }
        fn submit_and_reap(
            &mut self,
            _: &mut BufferPool,
            _: Wait,
            _: &mut Vec<Completion>,
        ) -> std::io::Result<usize> {
            match self.0 {}
        }
        fn register_pool(&mut self, _: &mut BufferPool) -> std::io::Result<()> {
            match self.0 {}
        }
        fn capabilities(&self) -> Capabilities {
            match self.0 {}
        }
        fn submit_stats(&self) -> SubmitStats {
            match self.0 {}
        }
    }
}

/// Sixteen bytes of OS randomness for a key-hash secret (ADR-0232 D2):
/// boot code, blocking, never a fixed fallback.
#[allow(clippy::disallowed_types, reason = "boot: key-hash entropy before cells start")]
fn os_entropy() -> std::io::Result<[u8; 16]> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn backend_name() -> &'static str {
    #[cfg(target_os = "linux")]
    return "io_uring";
    #[cfg(target_os = "macos")]
    return "kqueue";
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    "none"
}

/// The checkpoint cap's replay term (ADR-0088 D4 as amended — third
/// amendment, review of 2026-08-28): a conservative interpolation from
/// the two probed geometries, with its assumptions named. The probe
/// measured one reader (`qd1`) and four (`qd4`); nothing in between and
/// nothing beyond. With both rows:
///
/// - one cell: `qd1` — measured directly, no assumption;
/// - two to four cells: `min(qd1, qd4 ÷ 4)` — the **four-reader share**,
///   conservative under A1 (a reader's share does not grow with more
///   contending readers: `agg(n)/n ≥ agg(4)/4` for `n ≤ 4`); the earlier
///   `qd4 ÷ cells` assumed `agg(2) = agg(4)`, which is optimistic;
/// - more than four cells: `min(qd1, qd4 ÷ cells)` — conservative under
///   A2 (the aggregate does not fall as readers grow past four:
///   `agg(n) ≥ agg(4)`), the one assumption a probe at the node's own
///   geometry would remove.
///
/// With the four-reader row only (a schema-3 file): `qd4 ÷ max(cells,
/// 4)`. With the one-reader row only: `qd1 ÷ cells` (A2 again). With
/// neither: the D4 constant. `cells = 0` counts as one.
fn replay_bytes_per_s_per_cell(read_qd4: u64, read_qd1: u64, cells: u16) -> u64 {
    let cells = u64::from(cells.max(1));
    match (read_qd4, read_qd1) {
        (0, 0) => inf_server::DEFAULT_REPLAY_BYTES_PER_S,
        (qd4, 0) => qd4 / cells.max(4),
        (0, qd1) => qd1 / cells,
        (_, qd1) if cells == 1 => qd1,
        (qd4, qd1) => qd1.min(qd4 / cells.max(4)),
    }
}

/// The boot line's account of the rows [`replay_bytes_per_s_per_cell`]
/// used, so a schema-3 file's quarter-share rule is visible as such.
fn replay_term_origin(read_qd4: u64, read_qd1: u64, cells: u16) -> String {
    let cells = cells.max(1);
    match (read_qd4, read_qd1) {
        (0, 0) => "the D4 constant — no probed read row".to_owned(),
        (qd4, 0) => {
            format!("qd4 read row only {} MiB/s (schema-3 file) ÷ max({cells}, 4) cells", qd4 >> 20)
        }
        (0, qd1) => format!("qd1 read row only {} MiB/s ÷ {cells} cells", qd1 >> 20),
        (_, qd1) if cells == 1 => format!("probed read row qd1 {} MiB/s (one cell)", qd1 >> 20),
        (qd4, qd1) if cells <= 4 => format!(
            "min(probed read rows qd1 {} MiB/s, qd4 {} MiB/s ÷ 4 — the four-reader share at \
             {cells} cells, assumption A1)",
            qd1 >> 20,
            qd4 >> 20
        ),
        (qd4, qd1) => format!(
            "min(probed read rows qd1 {} MiB/s, qd4 {} MiB/s ÷ {cells} cells, assumption A2)",
            qd1 >> 20,
            qd4 >> 20
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inf_foundation::{DeviceIdentity, IdentityVerdict};

    #[test]
    fn explicit_pin_stride_preserves_default_and_bounds_cell_placement() {
        let two = inf_foundation::CellCount::new(2).expect("two cells");
        let mut args = Args { pin_start: Some(4), cells: two, ..Args::default() };
        assert_eq!(args.pin_stride, 2);
        assert_eq!(args.cell_cpu(0).unwrap(), Some(4));
        assert_eq!(args.cell_cpu(1).unwrap(), Some(6));
        args.pin_stride = 1;
        assert_eq!(args.cell_cpu(1).unwrap(), Some(5));
        args.pin_start = Some(usize::MAX);
        assert!(args.cell_cpu(1).is_err());
        args.pin_start = None;
        assert_eq!(args.cell_cpu(1).unwrap(), None);
    }

    fn props(schema: u64, uuid: &str, block: u32) -> inf_server::IoProperties {
        inf_server::IoProperties {
            probe_schema: schema,
            identity: DeviceIdentity {
                fs_type: "ext4".into(),
                fs_uuid: uuid.into(),
                device_path: "/dev/nvme0n1p3".into(),
                block_logical_bytes: block,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Review L14 (batch 19): the boot line abbreviates by character,
    /// never by byte — an operator-edited multi-byte `fs_uuid` is a
    /// truncated note, not a boot panic.
    #[test]
    fn short_uuid_abbreviates_by_character() {
        assert_eq!(short_uuid(""), "(no uuid)");
        assert_eq!(short_uuid("c97c5418-ec09"), "uuid c97c5418…");
        assert_eq!(short_uuid("ééééééééé"), "uuid éééééééé…");
        // Byte 8 falls inside a 3-byte character: the old byte slice panicked.
        assert_eq!(short_uuid("€€€€€€€€€"), "uuid €€€€€€€€…");
        assert_eq!(short_uuid("ab"), "uuid ab…");
    }

    fn device(uuid: &str) -> DeviceIdentity {
        DeviceIdentity {
            fs_type: "ext4".into(),
            fs_uuid: uuid.into(),
            device_path: "/dev/nvme0n1p3".into(),
            ..Default::default()
        }
    }

    /// ADR-0091 D1 (review of 2026-08-26): a foreign model is decided by
    /// its identity before its block size is judged — `auto` re-probes
    /// it even when the stale file's block size would be refused; `off`
    /// refuses naming the device, not the block.
    #[test]
    fn a_foreign_model_is_reprobed_or_refused_before_its_block_size_is_judged() {
        let foreign = props(3, "0000-dead", 8192);
        let here = device("c97c5418");
        assert!(matches!(
            existing_file_decision(&foreign, &here, DeviceProbe::Auto),
            FileDecision::Reprobe(reason) if reason.contains("uuid")
        ));
        assert!(matches!(
            existing_file_decision(&foreign, &here, DeviceProbe::Off),
            FileDecision::Refuse(reason) if reason.contains("uuid")
        ));
    }

    /// A model that describes this device is used, and only then does the
    /// block-size rule apply (`check_block_size` refuses 8 KiB blocks).
    #[test]
    fn a_verified_model_is_used_and_its_block_size_is_then_checked() {
        let here = device("c97c5418");
        let ok = props(3, "c97c5418", 512);
        assert_eq!(
            existing_file_decision(&ok, &here, DeviceProbe::Off),
            FileDecision::Use(IdentityVerdict::Verified)
        );
        assert!(check_block_size(&ok).is_ok());
        let wide = props(3, "c97c5418", 8192);
        assert_eq!(
            existing_file_decision(&wide, &here, DeviceProbe::Auto),
            FileDecision::Use(IdentityVerdict::Verified)
        );
        assert!(check_block_size(&wide).unwrap_err().contains("8192 bytes"));
        // Schema ≤ 2 carries no identity: used, unverifiable, either mode.
        let legacy = props(2, "", 512);
        assert_eq!(
            existing_file_decision(&legacy, &here, DeviceProbe::Off),
            FileDecision::Use(IdentityVerdict::Unverifiable)
        );
    }

    /// A freshly probed file's verdict is re-derived from the device: an
    /// empty identity block is `unverifiable`, a matching one `verified`,
    /// and a mismatch is a probe-integrity error, never a silent
    /// `verified`.
    #[test]
    fn a_probed_file_reports_the_verdict_the_device_supports() {
        let here = device("c97c5418");
        let empty = props(3, "", 512);
        let mut empty = empty;
        empty.identity = DeviceIdentity::default();
        assert_eq!(
            probed_identity_verdict(&empty, &DeviceIdentity::default()),
            Ok(IdentityVerdict::Unverifiable)
        );
        assert_eq!(
            probed_identity_verdict(&props(3, "c97c5418", 512), &here),
            Ok(IdentityVerdict::Verified)
        );
        assert!(
            probed_identity_verdict(&props(3, "0000-dead", 512), &here)
                .unwrap_err()
                .contains("does not match the device")
        );
    }

    /// ADR-0088 D4 as amended twice: the replay term is conservative at
    /// every cell count — `min(qd1, qd4 ÷ cells)` with both rows, the
    /// quarter-share rule on a schema-3 file, `qd1 ÷ cells` with the
    /// one-reader row alone, the constant with neither.
    #[test]
    fn replay_term_is_the_probed_read_row_per_cell_or_the_constant() {
        const QD4: u64 = 1_083_000_000;
        const QD1: u64 = 612_000_000;
        // Neither row: the D4 constant at every cell count.
        assert_eq!(replay_bytes_per_s_per_cell(0, 0, 1), inf_server::DEFAULT_REPLAY_BYTES_PER_S);
        assert_eq!(replay_bytes_per_s_per_cell(0, 0, 8), inf_server::DEFAULT_REPLAY_BYTES_PER_S);
        // Both rows: one reader's rate bounds the small node, the
        // aggregate's share the large one (they cross between 1 and 2).
        assert_eq!(replay_bytes_per_s_per_cell(QD4, QD1, 1), QD1);
        // Two and three cells take the four-reader share, not qd4 ÷ cells
        // (the review of 2026-08-28: a two-reader aggregate can be lower
        // than the four-reader one — `qd4 ÷ 2` was unsupported).
        assert_eq!(replay_bytes_per_s_per_cell(QD4, QD1, 2), 270_750_000);
        assert_eq!(replay_bytes_per_s_per_cell(QD4, QD1, 3), 270_750_000);
        assert_eq!(replay_bytes_per_s_per_cell(QD4, QD1, 4), 270_750_000);
        assert_eq!(replay_bytes_per_s_per_cell(QD4, QD1, 8), 135_375_000);
        // A one-reader row below the four-reader share binds everywhere.
        assert_eq!(replay_bytes_per_s_per_cell(QD4, 200_000_000, 2), 200_000_000);
        // The four-reader row only (a schema-3 file): never more than a
        // quarter share, even at one cell.
        assert_eq!(replay_bytes_per_s_per_cell(QD4, 0, 1), 270_750_000);
        assert_eq!(replay_bytes_per_s_per_cell(QD4, 0, 4), 270_750_000);
        assert_eq!(replay_bytes_per_s_per_cell(QD4, 0, 8), 135_375_000);
        // The one-reader row only: divided across the cells.
        assert_eq!(replay_bytes_per_s_per_cell(0, QD1, 1), QD1);
        assert_eq!(replay_bytes_per_s_per_cell(0, QD1, 8), 76_500_000);
        // Zero cells counts as one.
        assert_eq!(replay_bytes_per_s_per_cell(QD4, QD1, 0), QD1);
        assert_eq!(replay_bytes_per_s_per_cell(QD4, 0, 0), 270_750_000);
        // The boot line names the rows it used.
        assert!(replay_term_origin(0, 0, 4).contains("D4 constant"));
        assert!(replay_term_origin(QD4, 0, 1).contains("schema-3 file"));
        assert!(replay_term_origin(QD4, 0, 1).contains("max(1, 4)"));
        assert!(replay_term_origin(0, QD1, 8).contains("qd1 read row only"));
        assert!(replay_term_origin(QD4, QD1, 2).contains("four-reader share at 2 cells"));
        assert!(replay_term_origin(QD4, QD1, 8).contains("÷ 8 cells, assumption A2"));
        assert!(replay_term_origin(QD4, QD1, 1).contains("(one cell)"));
    }
}

#[cfg(test)]
mod cache_boot_tests {
    use super::*;

    #[global_allocator]
    pub(crate) static ALLOC: inf_alloc::CountingAllocator = inf_alloc::CountingAllocator::new();

    #[test]
    fn cache_refusal_propagates_through_production_boot_before_listen() {
        for skip in 0..2 {
            let config = inf_server::ConfigStore::with_path_cache_capacity(
                inf_server::ProgramCacheCapacity::try_from(4).unwrap(),
            );
            let mut group = inf_server::CacheBootGroup::new(core::num::NonZeroU16::MIN);
            let permit = group.next().unwrap();
            let guard = ALLOC.refuse_after(skip).unwrap();
            let result = boot_node_info(config, KeyHasher::default(), permit);
            let triggered = guard.was_triggered();
            drop(guard);
            assert!(triggered, "cache reservation was not reached");
            let error = result.expect_err("boot must propagate cache allocation refusal");
            assert_eq!(error.kind(), std::io::ErrorKind::OutOfMemory);
            assert!(
                error
                    .get_ref()
                    .and_then(|source| {
                        source.downcast_ref::<std::collections::TryReserveError>()
                    })
                    .is_some()
            );
        }
    }
}
